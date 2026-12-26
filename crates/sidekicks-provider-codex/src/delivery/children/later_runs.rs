//! A Codex helper lives on past its run: a message a conversation sends it, by v2's
//! `followup_task` or `send_message`, starts its next turn, which opens a new own run beneath the
//! run that carried the message. Codex puts the message's `interacted` item on the sender's turn
//! only once its send returned, so the helper's turn can start first: that run then starts beneath
//! the lead's and moves once as the item is read, or, with no one live lead run, opens then.

use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, InboundOutcome};
use sidekicks_provider::run::posture::RunDelivery;

use super::{ChildRunLookup, CodexHelperStart};
use crate::app_server_protocol::{
    ITEM_STARTED_METHOD, SUB_AGENT_ACTIVITY_ITEM_TYPE, TURN_START_METHOD, TURN_STARTED_METHOD,
};
use crate::attachments::compose_codex_text_input;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::{CodexChildRun, CodexHelperMessage};
use crate::delivery::rows::{CODEX_INTERACTED_ACTIVITY_KIND, CodexRowRun, item_type};
use crate::permission_level::compose_codex_approvals_reviewer;
use crate::run::start::record::{CodexRunCallDependencies, CodexTurnStartOutcome};
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::calls::CodexSessionTask;
use crate::session::controls::IdleApproval;
use crate::session::errors::CodexError;
use crate::session::establishment::helpers::bind_codex_helper_run;
use crate::session::slots::no_live_session_refusal;
use crate::session::starting_level::read_allowed_levels;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::CodexTurnStartParams;
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

/// Whether an item is a message sent a helper: v2's `subAgentActivity` of kind `interacted`.
pub(crate) fn is_codex_helper_message(item: &Map<String, Value>) -> bool {
    item_type(item) == Some(SUB_AGENT_ACTIVITY_ITEM_TYPE)
        && item.get("kind").and_then(Value::as_str) == Some(CODEX_INTERACTED_ACTIVITY_KIND)
}

impl CodexFrameDelivery {
    /// Reads the message `item`, the call `tool_call_id` that `sender_thread_id` sent a helper on
    /// `carrier`, the run live on that conversation: a helper whose turn waits on it opens its own
    /// run beneath `carrier`, one whose new own run started beneath the lead's moves beneath
    /// `carrier` once, and a resting helper keeps it for its next turn. A helper still running
    /// takes the message into the run it has.
    pub(crate) async fn note_helper_message(
        &self,
        record: &mut CodexSessionRecord,
        item: &Map<String, Value>,
        tool_call_id: &str,
        sender_thread_id: &str,
        carrier: &CodexRowRun,
    ) {
        let Some(helper_thread_id) = read_non_empty_string(item, "agentThreadId") else {
            return;
        };
        let message = CodexHelperMessage {
            tool_call_id: Some(tool_call_id.to_owned()),
            sender_thread_id: sender_thread_id.to_owned(),
            carrier: carrier.clone(),
        };
        if record
            .delivery
            .waiting_helper_thread_ids
            .remove(helper_thread_id)
        {
            self.open_own_run(record, helper_thread_id, message, ITEM_STARTED_METHOD)
                .await;
            return;
        }
        if record
            .delivery
            .uncarried_helper_thread_ids
            .remove(helper_thread_id)
        {
            self.correct_helper_parent(record, helper_thread_id, message)
                .await;
            return;
        }
        if record
            .delivery
            .resting_helper_by_thread_id
            .contains_key(helper_thread_id)
        {
            record
                .delivery
                .helper_message_by_thread_id
                .insert(helper_thread_id.to_owned(), message);
        }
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

    /// Admit a direct-input helper before sending anything to its thread. No later
    /// parent can inherit the old approval. An unanswered start keeps its admitted
    /// route for the actual frames, and never goes out a second time.
    pub(crate) async fn continue_approved_helper(
        &self,
        task: &mut CodexSessionTask<'_>,
        runs: &CodexRunCallDependencies,
        target: &IdleApproval,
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
        let carrier = self
            .approval_carrier(record, target, parent)
            .ok_or_else(missing)?;
        let _payer = record
            .service
            .hold_payer(&target.provider_account_id, &target.connection)?;
        let words = target.words()?;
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
        )
        .await?;
        if !levels.contains(&level)
            || record.running_posture() != target.posture
            || record.needs_turn_repair()
        {
            return Err(missing());
        }
        target.hook_admission.verify(&record.service)?;
        let params = CodexTurnStartParams {
            thread_id: thread.to_owned(),
            input: vec![compose_codex_text_input(words)],
            approvals_reviewer: Some(compose_codex_approvals_reviewer(level).into()),
            skill_pack: Arc::clone(&record.thread_settings.skill_pack),
            cyber_access_program: None,
            collaboration_mode: None,
            model: None,
            client_user_message_id: None,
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
        record
            .delivery
            .resting_helper_by_thread_id
            .get_mut(thread)
            .ok_or_else(missing)?
            .hook_turn_id = None;
        self.open_own_run(record, thread, carrier, TURN_START_METHOD)
            .await;
        let child_run = record
            .delivery
            .child_run_by_thread_id
            .get(thread)
            .and_then(|child| child.admission.as_ref())
            .map(|admission| admission.run_id);
        let outcome = async {
            let run = child_run.ok_or_else(missing)?;
            target.hook_admission.verify(&record.service)?;
            let gate = RunDelivery::for_existing(&runs.execution_postures, record.session_id, run)
                .ok_or_else(missing)?;
            if self
                .dependencies
                .stopped_helpers
                .is_stopped_with_every_agent(record.session_id, thread)
                || task.routing.gate().is_intended_close_signaled()
                || runs
                    .execution_postures
                    .resolved_posture_for(&parent)
                    .as_ref()
                    != Some(&target.posture)
                || !gate.confirm(run, &target.posture)
            {
                return Err(CodexError::TurnWithdrawn { run_id: run });
            }
            let reply = target
                .connection
                .request_guarded_start(TURN_START_METHOD, &params, &target.hook_admission.guards())
                .await;
            Ok(CodexTurnStartOutcome::of_request(reply, TURN_START_METHOD))
        }
        .await
        .unwrap_or_else(CodexTurnStartOutcome::NotStarted);
        match outcome {
            CodexTurnStartOutcome::Started { turn_id } => {
                self.start_next_own_run(record, thread, &turn_id).await;
                Ok(())
            }
            CodexTurnStartOutcome::Unclear(error) => Err(error),
            CodexTurnStartOutcome::NotStarted(error) => {
                self.finish_child(record, thread, target.last_turn_id.as_deref(), Err(&error))
                    .await;
                Err(error)
            }
        }
    }

    fn approval_carrier(
        &self,
        record: &CodexSessionRecord,
        target: &IdleApproval,
        parent: RunId,
    ) -> Option<CodexHelperMessage> {
        let thread = target.thread_id.as_str();
        let resting = record.delivery.resting_helper_by_thread_id.get(thread)?;
        if resting.multi_agent_version != CodexMultiAgentVersion::V1
            || resting.hook_turn_id != target.last_turn_id
            || record.delivery.child_run_by_thread_id.contains_key(thread)
            || record.delivery.waiting_helper_thread_ids.contains(thread)
            || self
                .dependencies
                .stopped_helpers
                .is_stopped_with_every_agent(record.session_id, thread)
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
        let outcome = self.send(record, correction, ITEM_STARTED_METHOD).await;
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
