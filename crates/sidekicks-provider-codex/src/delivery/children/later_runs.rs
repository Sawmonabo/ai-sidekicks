//! A Codex helper lives on past its run. A message can queue or wake it. Only its next
//! turn opens an own run beneath the sender's. Codex puts `interacted` on the sender's turn
//! only once its send returned, so the helper's turn can start first: that run then starts beneath
//! the lead's and moves once as the item is read, or, with no one live lead run, opens then.

use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{
    IdleHelperReceipt, IdleHelperSend, IdleHelperTarget,
};
use sidekicks_provider::driver::ports::MessageReceipt;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{
    DeliveryBinding, DirectHelperSource, InboundDelivery, InboundOutcome,
};
use sidekicks_provider::run::posture::RunDelivery;
use tokio::sync::oneshot;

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
use crate::session::calls::{CodexSessionTask, call_codex_session};
use crate::session::controls::{IdleConversation, IdleHelperInput};
use crate::session::errors::CodexError;
use crate::session::establishment::continuation::receipt;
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

/// A queued opening is settled outside the session task after the child echoes it.
pub(crate) struct HelperOpening {
    run: RunId,
    record: IdleHelperReceipt,
    echo: oneshot::Receiver<()>,
    shutdown: tokio_util::sync::CancellationToken,
    unclear: bool,
}

impl IdleConversation {
    /// Use the same actor and carrier check for both direct inputs.
    pub(crate) async fn start_helper(self, input: IdleHelperInput) -> Result<(), CodexError> {
        let inbound = self.inbound.clone();
        let opening = call_codex_session(&inbound, |reply| {
            crate::session::inbound::CodexSessionCall::ContinueHelper {
                target: Box::new(self),
                input,
                reply,
            }
        })
        .await??;
        // Let the actor process the echo. A turn/start reply alone proves
        // neither that the opening passed the hooks nor that it was taken.
        let Some(mut opening) = opening else {
            return Ok(());
        };
        let taken = tokio::select! {
            biased;
            result = &mut opening.echo => Some(result.is_ok()),
            () = inbound.closed() => None,
            () = opening.shutdown.cancelled() => None,
            () = tokio::time::sleep(CODEX_REQUEST_TIMEOUT), if opening.unclear => None,
        };
        // An echo racing the deadline either won this channel or will reach
        // the session chain through the retained physical dispatch.
        if taken.unwrap_or_else(|| {
            opening.echo.close();
            opening.echo.try_recv().is_ok()
        }) {
            return (opening.record)(MessageReceipt::Taken(opening.run))
                .await
                .map_err(CodexError::Driver);
        }
        (opening.record)(MessageReceipt::Unanswered { priority: false })
            .await
            .map_err(CodexError::Driver)?;
        Err(receipt::unconfirmed(TURN_START_METHOD))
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

    /// Listing is local. A person's send may reattach its own resting helper.
    /// A discussion always needs the original live carrier and subscription.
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
            || thread == record.thread_id
        {
            return None;
        }
        let registered = task.routing.is_helper_thread(thread);
        let resting = record.delivery.resting_helper_by_thread_id.get(thread);
        if let Some(owner) = expected.direct_owner {
            let source = Some(DirectHelperSource::Message(expected.previous));
            if owner != record.lead_agent_id
                || record.binding_id.is_none()
                || !self.available_for_input(record, thread, source)
                || (registered && resting.is_none())
                || resting.is_some_and(|child| {
                    child.agent_id != owner
                        || child.multi_agent_version != CodexMultiAgentVersion::V1
                        || child
                            .admission
                            .as_ref()
                            .is_some_and(|last| last.run_id != expected.previous)
                })
            {
                return None;
            }
        } else {
            if !registered {
                return None;
            }
            self.direct_carrier(record, thread, expected.parent, expected.previous)?;
        }
        let last_turn_id = resting.and_then(|child| child.hook_turn_id.clone());
        let connection = record.service.connection().ok()?;
        let service = Arc::clone(&record.service);
        let inbound = record.inbound.clone();
        let posture = record.running_posture();
        let root_thread_id = record.thread_id.clone();
        if !service.registered_on(&inbound, &root_thread_id)
            || (registered && !service.registered_on(&inbound, thread))
            || !service.serves_account_on(&record.provider_account_id, &connection)
        {
            return None;
        }
        // Listing drops the selection immediately. A send reserves capacity first,
        // then keeps the login from changing until the actor accepts or refuses it.
        Some(Box::new(move |message| {
            Box::pin(async move {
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
                if expected.direct_owner.is_some() {
                    if message.authority.is_canceled() || message.shutdown.is_cancelled() {
                        return Err(no_live_session_refusal(expected.session_id).into());
                    }
                    target.reopen_helper(&service).await?;
                }
                target
                    .start_helper(IdleHelperInput::Message(expected, message, selected))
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
    ) -> Result<Option<HelperOpening>, CodexError> {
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
        let (words, direct, carrier, message, approval, _lease) = match input {
            IdleHelperInput::Approved(words, pending, event) => (
                words,
                Some(DirectHelperSource::Approval(pending.denied)),
                None,
                None,
                Some((pending, event)),
                None,
            ),
            IdleHelperInput::Message(expected, mut message, lease) => {
                let (direct, carrier) = match expected.direct_owner {
                    Some(owner) if owner == record.lead_agent_id => {
                        (Some(DirectHelperSource::Message(expected.previous)), None)
                    }
                    Some(_) => return Err(missing()),
                    None => (
                        None,
                        Some(
                            self.direct_carrier(record, thread, parent, expected.previous)
                                .ok_or_else(missing)?,
                        ),
                    ),
                };
                (
                    std::mem::take(&mut message.words),
                    direct,
                    carrier,
                    Some(message),
                    None,
                    Some(lease),
                )
            }
        };
        let _payer = record
            .service
            .hold_payer(&target.provider_account_id, &target.connection)?;
        // Native status also covers a start whose notification is queued behind
        // this call. Keep the helper's model, role, environment and instructions.
        let reading = request_thread_reading(&target.connection, thread, CODEX_REQUEST_TIMEOUT)
            .await?
            .filter(|reading| reading.accepts_helper_input(thread, CodexThreadStatus::Idle))
            .ok_or_else(missing)?;
        let level = record.effective_level();
        let levels = read_allowed_levels(
            &target.connection,
            Some(reading.folder.as_deref().map_or(
                record.thread_settings.working_directory.as_path(),
                std::path::Path::new,
            )),
            reading.model.as_deref(),
            Some(thread),
        )
        .await?;
        if !levels.contains(&level)
            || record.running_posture() != target.posture
            || record.needs_turn_repair()
            || message.as_ref().is_some_and(|message| {
                message.authority.is_canceled() || message.shutdown.is_cancelled()
            })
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
            client_user_message_id: message.as_ref().map(|message| message.item_id.to_string()),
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
        if let Some(source) = direct {
            self.open_direct_run(record, target, &reading, parent, source)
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
            record.delivery.helper_settings.insert(
                thread.to_owned(),
                super::CodexHelperSettings::read(&reading),
            );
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
            if let Some(message) = message {
                let settle = (message.admit)(run).await.map_err(CodexError::Driver)?;
                receipt = Some((message.item_id, run, settle, message.shutdown.clone()));
                // A native send may have started a turn while the engine and the
                // queue checked admission. turn/start can steer an existing turn.
                if matches!(direct, Some(DirectHelperSource::Message(_))) {
                    request_thread_reading(&target.connection, thread, CODEX_REQUEST_TIMEOUT)
                        .await?
                        .filter(|current| {
                            current.accepts_helper_input(thread, CodexThreadStatus::Idle)
                                && current.spawned_by == reading.spawned_by
                                && current.agent_role == reading.agent_role
                                && current.folder == reading.folder
                                && current.model == reading.model
                        })
                        .ok_or_else(missing)?;
                }
                if message.authority.is_canceled() || message.shutdown.is_cancelled() {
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
                || (direct.is_none()
                    && runs
                        .execution_postures
                        .resolved_posture_for(&parent)
                        .as_ref()
                        != Some(&target.posture))
                || !gate.confirm(run, &target.posture)
            {
                return Err(CodexError::TurnWithdrawn { run_id: run });
            }
            if direct.is_some() {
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
                self.dependencies
                    .stopped_helpers
                    .release(record.session_id, thread);
            }
            if let Some((pending, event)) = approval {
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
        let unclear = matches!(&outcome, CodexTurnStartOutcome::Unclear(_));
        match outcome {
            CodexTurnStartOutcome::Started { turn_id } => {
                self.start_next_own_run(record, thread, &turn_id).await;
            }
            CodexTurnStartOutcome::Unclear(error) => {
                if receipt.is_none() {
                    return Err(error);
                }
                // The written start may still supply its turn and exact item
                // through the subscription even when the RPC reply was lost.
            }
            CodexTurnStartOutcome::NotStarted(error) => {
                let recorded = match receipt {
                    Some((_, _, settle, _)) => settle(MessageReceipt::Refused)
                        .await
                        .map_err(CodexError::Driver),
                    None => Ok(()),
                };
                self.finish_child(record, thread, target.last_turn_id.as_deref(), Err(&error))
                    .await;
                return recorded.and(Err(error));
            }
        }
        Ok(receipt.map(|(item, run, settle, shutdown)| {
            let (send, echo) = oneshot::channel();
            record.helper_openings.insert(run, (item, send));
            HelperOpening {
                run,
                record: settle,
                unclear,
                shutdown,
                echo,
            }
        }))
    }

    fn direct_carrier(
        &self,
        record: &CodexSessionRecord,
        thread: &str,
        parent: RunId,
        previous: RunId,
    ) -> Option<CodexHelperMessage> {
        let resting = self.direct_recipient(record, thread, None)?;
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
        // Keep the node's identity, but take this run's own settings.
        let helper_start = CodexHelperStart {
            name: None,
            role: None,
            provider_path: None,
            ask: None,
            settings: record
                .delivery
                .helper_settings
                .get(helper_thread_id)
                .cloned()
                .unwrap_or_default(),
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
                false,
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
        // Even the provisional parent's own receipt supplies a missing call id.
        if bound.parent_run_id != message.carrier.run_id {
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
