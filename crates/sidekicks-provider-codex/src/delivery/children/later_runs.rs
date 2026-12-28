//! A Codex helper lives on past its run. A message can queue or wake it. Only its next
//! turn opens an own run beneath the sender's. Codex puts `interacted` on the sender's turn
//! only once its send returned, so the helper's turn can start first: that run then starts beneath
//! the lead's and moves once as the item is read, or, with no one live lead run, opens then.

use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{IdleHelperSend, IdleHelperTarget};
use sidekicks_provider::driver::ports::MessageReceipt;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, InboundOutcome};
use sidekicks_provider::run::posture::RunDelivery;

use super::{ChildRunLookup, CodexHelperStart};
use crate::app_server_protocol::{
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, ITEM_COMPLETED_METHOD, ITEM_STARTED_METHOD,
    SUB_AGENT_ACTIVITY_ITEM_TYPE, TURN_START_METHOD, TURN_STARTED_METHOD,
};
use crate::attachments::compose_codex_text_input;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::{CodexChildRun, CodexHelperMessage};
use crate::delivery::rows::{CODEX_INTERACTED_ACTIVITY_KIND, CodexRowRun, item_type};
use crate::permission_level::compose_codex_approvals_reviewer;
use crate::run::start::record::{CodexRunCallDependencies, CodexTurnStartOutcome};
use crate::service::hook_listing::HookAdmission;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::service::supervisor::running_turns::CodexTurnLease;
use crate::session::calls::CodexSessionTask;
use crate::session::controls::{IdleConversation, IdleHelperInput};
use crate::session::errors::CodexError;
use crate::session::establishment::helpers::bind_codex_helper_run;
use crate::session::slots::no_live_session_refusal;
use crate::session::starting_level::read_allowed_levels;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::CodexTurnStartParams;
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

/// The sender and exact recipient of a native call. A receipt alone never starts a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelperReceipt {
    /// Codex's recipient thread.
    pub(crate) thread: String,
    /// The recipient path reported by the named-agent tools.
    pub(crate) path: Option<String>,
    /// The call on the sender's turn.
    pub(crate) message: CodexHelperMessage,
}

impl HelperReceipt {
    /// Both a queued message and a follow-up report the recipient after dispatch.
    pub(crate) fn interaction(
        item: &Map<String, Value>,
        call: &str,
        sender: &str,
        carrier: &CodexRowRun,
    ) -> Option<Self> {
        if item_type(item) != Some(SUB_AGENT_ACTIVITY_ITEM_TYPE)
            || read_non_empty_string(item, "kind") != Some(CODEX_INTERACTED_ACTIVITY_KIND)
        {
            return None;
        }
        Some(Self {
            thread: read_non_empty_string(item, "agentThreadId")?.to_owned(),
            path: Some(read_non_empty_string(item, "agentPath")?.to_owned()),
            message: sent_message(call, sender, carrier),
        })
    }

    /// V1 names the sender and a single receiver on its completed input call.
    pub(crate) fn sent_input(
        item: &Map<String, Value>,
        call: &str,
        sender: &str,
        carrier: &CodexRowRun,
    ) -> Option<Self> {
        if item_type(item) != Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE)
            || read_non_empty_string(item, "tool") != Some("sendInput")
            || read_non_empty_string(item, "status") != Some("completed")
            || read_non_empty_string(item, "senderThreadId") != Some(sender)
        {
            return None;
        }
        let [Value::String(thread)] = item.get("receiverThreadIds")?.as_array()?.as_slice() else {
            return None;
        };
        (!thread.trim().is_empty()).then(|| Self {
            thread: thread.clone(),
            path: None,
            message: sent_message(call, sender, carrier),
        })
    }
}

fn sent_message(call: &str, sender: &str, carrier: &CodexRowRun) -> CodexHelperMessage {
    CodexHelperMessage {
        tool_call_id: Some(call.to_owned()),
        sender_thread_id: sender.to_owned(),
        carrier: carrier.clone(),
    }
}

impl CodexFrameDelivery {
    /// Keep the actual sender for the next turn or correct its parent once. Only a
    /// live sender's message to an unknown thread needs a lookup after restart.
    pub(crate) async fn note_helper_message(
        &self,
        record: &mut CodexSessionRecord,
        receipt: HelperReceipt,
        sender_turn: &str,
    ) -> Option<Box<HelperReceipt>> {
        let helper_thread_id = receipt.thread.as_str();
        let method = if receipt.path.is_some() {
            ITEM_STARTED_METHOD
        } else {
            ITEM_COMPLETED_METHOD
        };
        if record
            .delivery
            .waiting_helper_thread_ids
            .remove(helper_thread_id)
        {
            self.open_own_run(record, helper_thread_id, receipt.message, method)
                .await;
            return None;
        }
        if record
            .delivery
            .uncarried_helper_thread_ids
            .remove(helper_thread_id)
        {
            self.correct_helper_parent(record, helper_thread_id, receipt.message, method)
                .await;
            return None;
        }
        if record
            .delivery
            .resting_helper_by_thread_id
            .contains_key(helper_thread_id)
        {
            record
                .delivery
                .helper_message_by_thread_id
                .insert(receipt.thread, receipt.message);
            return None;
        }
        let sender = &receipt.message.sender_thread_id;
        let row = &receipt.message.carrier;
        if helper_thread_id == record.thread_id
            || helper_thread_id == sender.as_str()
            || record
                .delivery
                .child_run_by_thread_id
                .contains_key(helper_thread_id)
            || !is_carrier_live(record, &receipt.message)
        {
            return None;
        }
        let matches_turn = if sender == &record.thread_id {
            record.active_turn_run(sender_turn) == Some(row.run_id)
        } else {
            record
                .delivery
                .child_run_by_thread_id
                .get(sender)
                .is_some_and(|child| {
                    child.hook_turn_id.as_deref() == Some(sender_turn)
                        && child
                            .admission
                            .as_ref()
                            .is_some_and(|admission| admission.run_id == row.run_id)
                })
        };
        matches_turn.then(|| Box::new(receipt))
    }

    /// Opens a new own run of the resting helper on `helper_thread_id` as its next turn starts:
    /// beneath the run that carried the message read for it while that run is live, else beneath
    /// the lead's one live run, owed a move once its message is read, else once that message is
    /// read. A helper with a live run, none resting, or one stopped with every agent opens nothing.
    pub(crate) async fn start_next_own_run(
        &self,
        record: &mut CodexSessionRecord,
        helper_thread_id: &str,
        turn_id: &str,
    ) {
        if turn_id.trim().is_empty() {
            return;
        }
        let delivery = &mut record.delivery;
        if let Some(child) = delivery.child_run_by_thread_id.get_mut(helper_thread_id) {
            // The resume reply or the first start owns this run. A replayed
            // start cannot move a later turn's holds onto a different turn.
            if child.hook_turn_id.is_some() {
                return;
            }
            child.hook_turn_id = Some(turn_id.to_owned());
            if let Some(bound) = &child.bound {
                self.dependencies
                    .run_routes
                    .note_helper_turn(bound.child_run_id, turn_id);
            }
            return;
        }
        let Some(resting) = delivery
            .resting_helper_by_thread_id
            .get_mut(helper_thread_id)
        else {
            return;
        };
        if resting.hook_turn_id.as_deref() == Some(turn_id)
            || delivery
                .waiting_helper_thread_ids
                .contains(helper_thread_id)
        {
            return;
        }
        if self
            .dependencies
            .stopped_helpers
            .is_stopped_with_every_agent(record.session_id, helper_thread_id)
        {
            return;
        }
        // Starting a new turn ends the old run's authority even while we wait
        // for the message that identifies this turn's parent.
        resting.admission = None;
        resting.hook_turn_id = Some(turn_id.to_owned());
        let message = record
            .delivery
            .helper_message_by_thread_id
            .remove(helper_thread_id)
            .filter(|message| is_carrier_live(record, message));
        if let Some(message) = message {
            self.open_own_run(record, helper_thread_id, message, TURN_STARTED_METHOD)
                .await;
            return;
        }
        let Some(lead) = self.lead_row_run(record) else {
            record
                .delivery
                .waiting_helper_thread_ids
                .insert(helper_thread_id.to_owned());
            return;
        };
        let beneath_lead = CodexHelperMessage {
            tool_call_id: None,
            sender_thread_id: record.thread_id.clone(),
            carrier: lead,
        };
        if self
            .open_own_run(record, helper_thread_id, beneath_lead, TURN_STARTED_METHOD)
            .await
        {
            record
                .delivery
                .uncarried_helper_thread_ids
                .insert(helper_thread_id.to_owned());
        }
    }

    /// A listing reads only this actor's current ownership. A helper seen
    /// solely in earlier history needs a native sender to establish a route.
    pub(crate) fn select_idle_helper(
        &self,
        task: &mut CodexSessionTask<'_>,
        expected: IdleHelperTarget,
        selected: CodexTurnLease,
    ) -> Option<IdleHelperSend> {
        let record = &*task.record;
        let thread = expected.subagent_id.as_str();
        if record.session_id != expected.session_id
            || expected
                .account_pin
                .as_ref()
                .is_some_and(|pin| pin != &record.provider_account_id)
            || record.needs_turn_repair()
            || task.routing.gate().is_intended_close_signaled()
            || !task.routing.is_helper_thread(thread)
        {
            return None;
        }
        let resting = record.delivery.resting_helper_by_thread_id.get(thread)?;
        let last_turn_id = resting.hook_turn_id.clone();
        self.direct_carrier(record, thread, expected.parent, expected.previous)?;
        let connection = record.service.connection().ok()?;
        let service = Arc::clone(&record.service);
        let inbound = record.inbound.clone();
        let posture = record.running_posture();
        let root_thread_id = record.thread_id.clone();
        if !service.registered_on(&inbound, &root_thread_id)
            || !service.registered_on(&inbound, thread)
            || !service.serves_account_on(&record.provider_account_id, &connection)
        {
            return None;
        }
        // Listing drops the selection immediately. A send reserves capacity first,
        // then keeps the login from changing until the actor accepts or refuses it.
        Some(Box::new(move |message| {
            Box::pin(async move {
                let _lease = selected;
                // Capture hooks only on send. Checking a changed home can move the service.
                let payer = service
                    .provider_account_id()
                    .filter(|account| {
                        expected
                            .account_pin
                            .as_ref()
                            .is_none_or(|pin| pin == account)
                    })
                    .ok_or_else(|| no_live_session_refusal(expected.session_id))?;
                let target = IdleConversation {
                    session_id: expected.session_id,
                    inbound,
                    parent_run_id: Some(expected.parent),
                    last_turn_id,
                    posture,
                    hook_admission: HookAdmission::capture(&service, &connection, &payer)?,
                    thread_id: expected.subagent_id.as_str().to_owned(),
                    root_thread_id,
                    provider_account_id: payer,
                    connection,
                };
                target
                    .start_helper(IdleHelperInput::Discussion(expected.previous, message))
                    .await
                    .map_err(DriverError::from)
            })
        }))
    }

    /// Admit a direct-input helper before sending anything to its thread. A discussion
    /// stays bound to its original carrier. A pending approval follows its exact
    /// helper. An unanswered start keeps its admitted route for the actual frames.
    pub(crate) async fn continue_helper(
        &self,
        task: &mut CodexSessionTask<'_>,
        runs: &CodexRunCallDependencies,
        target: &IdleConversation,
        input: IdleHelperInput,
    ) -> Result<(), CodexError> {
        let missing = || no_live_session_refusal(target.session_id);
        let thread = target.thread_id.as_str();
        if task.routing.gate().is_intended_close_signaled()
            || !task.routing.is_helper_thread(thread)
        {
            return Err(missing());
        }
        let record = &mut *task.record;
        target.verify(
            &record.inbound,
            &record.service,
            &record.thread_id,
            &record.provider_account_id,
        )?;
        let parent = target.parent_run_id.ok_or_else(missing)?;
        let (words, previous, message, approval) = match input {
            IdleHelperInput::Approved(words, pending, event) => {
                (words, None, None, Some((pending, event)))
            }
            IdleHelperInput::Discussion(previous, message) => (
                message.words,
                Some(previous),
                Some((message.item_id, message.authority, message.admit)),
                None,
            ),
        };
        let carrier = previous
            .map(|previous| {
                self.direct_carrier(record, thread, parent, previous)
                    .ok_or_else(missing)
            })
            .transpose()?;
        let _payer = record
            .service
            .hold_payer(&target.provider_account_id, &target.connection)?;
        // Native status also covers a start whose notification is queued behind
        // this call. Keep the helper's model, role, environment and instructions.
        let reading = request_thread_reading(&target.connection, thread, CODEX_REQUEST_TIMEOUT)
            .await?
            .filter(|reading| {
                reading.id.as_deref() == Some(thread)
                    && reading.status == Some(CodexThreadStatus::Idle)
                    && reading.can_accept_direct_input
                    && reading.multi_agent_version == CodexMultiAgentVersion::V1
            })
            .ok_or_else(missing)?;
        let level = record.effective_level();
        let levels = read_allowed_levels(
            &target.connection,
            Some(
                reading
                    .folder
                    .as_deref()
                    .map(std::path::Path::new)
                    .unwrap_or(&record.thread_settings.working_directory),
            ),
            reading.model.as_deref(),
            Some(thread),
        )
        .await?;
        if !levels.contains(&level)
            || record.running_posture() != target.posture
            || record.needs_turn_repair()
            || message
                .as_ref()
                .is_some_and(|(_, authority, _)| authority.is_canceled())
        {
            return Err(missing());
        }
        target.hook_admission.verify(&record.service)?;
        let params = CodexTurnStartParams {
            additional_context: None,
            thread_id: thread.to_owned(),
            input: vec![compose_codex_text_input(words)],
            approvals_reviewer: Some(compose_codex_approvals_reviewer(level).into()),
            skill_pack: Arc::clone(&record.thread_settings.skill_pack),
            cyber_access_program: None,
            collaboration_mode: None,
            model: None,
            client_user_message_id: message.as_ref().map(|(id, ..)| id.to_string()),
            turn_trigger: None,
            root_turn_id: None,
            output_schema: None,
            effort: None,
            service_tier: None,
            service_tier_for_turn: None,
            environments: None,
        };
        // A direct start has no turn id until Codex accepts it. Never attach
        // the preceding turn's authority or stop to this new run.
        if let Some((pending, _)) = &approval {
            self.open_approved_run(record, target, &reading, parent, pending.denied)
                .await?;
        } else {
            let resting = record
                .delivery
                .resting_helper_by_thread_id
                .get_mut(thread)
                .ok_or_else(missing)?;
            if resting.hook_turn_id != target.last_turn_id {
                return Err(missing());
            }
            resting.hook_turn_id = None;
            self.open_own_run(
                record,
                thread,
                carrier.ok_or_else(missing)?,
                TURN_START_METHOD,
            )
            .await;
        }
        let child_run = record
            .delivery
            .child_run_by_thread_id
            .get(thread)
            .and_then(|child| child.admission.as_ref())
            .map(|admission| admission.run_id);
        let mut receipt = None;
        let outcome = async {
            let run = child_run.ok_or_else(missing)?;
            if let Some((_, authority, admit)) = message {
                receipt = Some(admit(run).await.map_err(queue_error)?);
                if authority.is_canceled() {
                    return Err(CodexError::TurnWithdrawn { run_id: run });
                }
            }
            target.hook_admission.verify(&record.service)?;
            let gate = RunDelivery::for_existing(&runs.execution_postures, record.session_id, run)
                .ok_or_else(missing)?;
            if self
                .dependencies
                .stopped_helpers
                .is_stopped_with_every_agent(record.session_id, thread)
                || task.routing.gate().is_intended_close_signaled()
                || (approval.is_none()
                    && runs
                        .execution_postures
                        .resolved_posture_for(&parent)
                        .as_ref()
                        != Some(&target.posture))
                || !gate.confirm(run, &target.posture)
            {
                return Err(CodexError::TurnWithdrawn { run_id: run });
            }
            if let Some((pending, event)) = approval {
                let child = record
                    .delivery
                    .child_run_by_thread_id
                    .get(thread)
                    .ok_or_else(missing)?;
                let bound = child.bound.as_ref().ok_or_else(missing)?;
                if bound.child_run_id != run
                    || bound.start_row_event_id.is_none()
                    || (child.turn_cap.is_some() && bound.turn_number.is_none())
                {
                    return Err(missing());
                }
                target.verify(
                    &record.inbound,
                    &record.service,
                    &record.thread_id,
                    &record.provider_account_id,
                )?;
                pending.send(target, &record.service, event).await?;
                target.hook_admission.verify(&record.service)?;
                if gate.current(run).as_ref() != Some(&target.posture)
                    || task.routing.gate().is_intended_close_signaled()
                    || self
                        .dependencies
                        .stopped_helpers
                        .is_stopped_with_every_agent(record.session_id, thread)
                {
                    return Err(CodexError::TurnWithdrawn { run_id: run });
                }
            }
            let reply = target
                .connection
                .request_guarded_start(TURN_START_METHOD, &params, &target.hook_admission.guards())
                .await;
            Ok(CodexTurnStartOutcome::of_request(reply, TURN_START_METHOD))
        }
        .await
        .unwrap_or_else(CodexTurnStartOutcome::NotStarted);
        let recorded = match (receipt, child_run) {
            (Some(record), Some(run)) => {
                let answer = match &outcome {
                    CodexTurnStartOutcome::Started { .. } => MessageReceipt::Taken(run),
                    CodexTurnStartOutcome::Unclear(_) => {
                        MessageReceipt::Unanswered { priority: false }
                    }
                    CodexTurnStartOutcome::NotStarted(_) => MessageReceipt::Refused,
                };
                record(answer).await.map_err(queue_error)
            }
            _ => Ok(()),
        };
        match outcome {
            CodexTurnStartOutcome::Started { turn_id } => {
                self.start_next_own_run(record, thread, &turn_id).await;
                recorded
            }
            CodexTurnStartOutcome::Unclear(error) => recorded.and(Err(error)),
            CodexTurnStartOutcome::NotStarted(error) => {
                self.finish_child(record, thread, target.last_turn_id.as_deref(), Err(&error))
                    .await;
                recorded.and(Err(error))
            }
        }
    }

    fn direct_carrier(
        &self,
        record: &CodexSessionRecord,
        thread: &str,
        parent: RunId,
        previous: RunId,
    ) -> Option<CodexHelperMessage> {
        let resting = self.direct_recipient(record, thread)?;
        if resting
            .admission
            .as_ref()
            .is_none_or(|admission| admission.run_id != previous)
        {
            return None;
        }
        let sender = &resting.parent_thread_id;
        let carrier = if sender == &record.thread_id {
            self.lead_row_run(record)?
        } else {
            let ChildRunLookup::Bound { run, .. } = record.child_run_on(sender) else {
                return None;
            };
            run
        };
        if carrier.run_id != parent
            || carrier.binding_id != resting.binding_id
            || record.binding_id.as_ref() != Some(&carrier.binding_id)
            || carrier.agent_id != resting.agent_id
        {
            return None;
        }
        Some(CodexHelperMessage {
            tool_call_id: None,
            sender_thread_id: sender.clone(),
            carrier,
        })
    }

    // Opens the resting helper's new own run beneath `message`'s run, naming its call where it
    // has one, read off `method`, clearing first the stop its last run took, so the run's turns go
    // through, while a run the daemon refuses stops it again; answers whether the engine started
    // or refused a run.
    async fn open_own_run(
        &self,
        record: &mut CodexSessionRecord,
        helper_thread_id: &str,
        message: CodexHelperMessage,
        method: &str,
    ) -> bool {
        let Some(resting) = record
            .delivery
            .resting_helper_by_thread_id
            .remove(helper_thread_id)
        else {
            return false;
        };
        self.dependencies
            .stopped_helpers
            .release(record.session_id, helper_thread_id);
        let CodexHelperMessage {
            tool_call_id,
            sender_thread_id,
            carrier,
        } = message;
        // The helper running on the sender's conversation is this run's parent helper.
        let parent_subagent_id = record
            .delivery
            .child_run_by_thread_id
            .get(&sender_thread_id)
            .map(|parent| parent.subagent_id.clone());
        let mut child = CodexChildRun {
            bound: None,
            agent_id: carrier.agent_id,
            binding_id: carrier.binding_id.clone(),
            parent_tool_call_id: tool_call_id,
            parent_thread_id: sender_thread_id,
            ..resting
        };
        // The helper's node already holds its names, path, model and effort.
        let helper_start = CodexHelperStart {
            name: None,
            role: None,
            provider_path: None,
            ask: None,
            model_id: None,
            effort: None,
            multi_agent_version: child.multi_agent_version,
        };
        child.bound = self
            .deliver_child_start(
                record,
                helper_thread_id,
                &mut child,
                carrier.run_id,
                parent_subagent_id,
                helper_start,
                None,
                method,
            )
            .await;
        let is_bound = child.bound.is_some();
        bind_codex_helper_run(
            record,
            &self.dependencies.run_routes,
            helper_thread_id.to_owned(),
            child,
        );
        is_bound
    }

    // Moves the live own run of the helper on `helper_thread_id`, started beneath the lead's
    // before `message` was read, beneath the run that carried it, where that run is another; once
    // the engine wrote the move, the run's end row goes there too. A refused move is the
    // dispatch's to report, and is not retried.
    async fn correct_helper_parent(
        &self,
        record: &mut CodexSessionRecord,
        helper_thread_id: &str,
        message: CodexHelperMessage,
        method: &str,
    ) {
        let Some(child) = record.delivery.child_run_by_thread_id.get(helper_thread_id) else {
            return;
        };
        let Some(bound) = &child.bound else {
            return;
        };
        if bound.parent_run_id == message.carrier.run_id {
            return;
        }
        let correction = InboundDelivery::ChildRunParentCorrected {
            binding: DeliveryBinding {
                binding_id: child.binding_id.clone(),
                operation: None,
            },
            child_run_id: bound.child_run_id,
            parent_run_id: message.carrier.run_id,
        };
        let outcome = self.send(record, correction, method).await;
        if !matches!(outcome, Some(InboundOutcome::Appended { .. })) {
            return;
        }
        if let Some(child) = record
            .delivery
            .child_run_by_thread_id
            .get_mut(helper_thread_id)
            && let Some(bound) = &mut child.bound
        {
            bound.parent_run_id = message.carrier.run_id;
            child.parent_tool_call_id = message.tool_call_id;
            child.parent_thread_id = message.sender_thread_id;
        }
    }
}

fn queue_error(error: DriverError) -> CodexError {
    CodexError::Transport {
        detail: "Couldn’t record the message for this Sidekick.".to_owned(),
        cause: Some(Box::new(error)),
    }
}

// Whether the run that carried `message` is still live on its sender's conversation: a turn of
// the session's own, or the sender helper's bound run.
fn is_carrier_live(record: &CodexSessionRecord, message: &CodexHelperMessage) -> bool {
    let run_id = message.carrier.run_id;
    if message.sender_thread_id == record.thread_id {
        return record
            .active_turns
            .iter()
            .any(|(_, active_run_id)| *active_run_id == run_id);
    }
    matches!(
        record.child_run_on(&message.sender_thread_id),
        ChildRunLookup::Bound { run, .. } if run.run_id == run_id
    )
}
