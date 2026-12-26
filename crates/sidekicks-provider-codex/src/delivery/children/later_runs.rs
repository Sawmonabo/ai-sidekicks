//! A Codex helper lives on past its run: a message a conversation sends it, by v2's
//! `followup_task` or `send_message`, starts its next turn, which opens a new own run beneath the
//! run that carried the message. Codex puts the message's `interacted` item on the sender's turn
//! only once its send returned, so the helper's turn can start first: that run then starts beneath
//! the lead's and moves once as the item is read, or, with no one live lead run, opens then.

use serde_json::{Map, Value};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, InboundOutcome};

use super::{ChildRunLookup, CodexHelperStart};
use crate::app_server_protocol::{
    ITEM_STARTED_METHOD, SUB_AGENT_ACTIVITY_ITEM_TYPE, TURN_STARTED_METHOD,
};
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::{CodexChildRun, CodexHelperMessage};
use crate::delivery::rows::{CODEX_INTERACTED_ACTIVITY_KIND, CodexRowRun, item_type};
use crate::session::establishment::helpers::bind_codex_helper_run;
use crate::session::state::CodexSessionRecord;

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
