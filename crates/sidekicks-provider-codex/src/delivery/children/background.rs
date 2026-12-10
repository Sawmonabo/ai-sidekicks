//! Moving a Codex conversation's helpers to the background: a v2 wait wakes on input steered into
//! its turn, so the person's move steers a note into the turn whose wait is open, and once Codex
//! takes it, by its answer or by the note's echo, every live helper of that conversation is
//! recorded as in the background. A later wait on the same conversation waits on them again, which
//! ends their move, and a move Codex takes after such a wait opened records nothing.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::subagent::SubagentLifecyclePayload;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, LateAppendableRow};

use super::subagent_row;
use crate::app_server_protocol::{
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, ITEM_STARTED_METHOD, THREAD_RESUME_METHOD, TURN_STEER_METHOD,
};
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::rows::{CODEX_WAIT_AGENT_TOOL, item_type};
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::state::CodexSessionRecord;

/// Whether an item is a conversation's wait on its helpers.
pub(crate) fn is_codex_wait_call(item: &Map<String, Value>) -> bool {
    item_type(item) == Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE)
        && item.get("tool").and_then(Value::as_str) == Some(CODEX_WAIT_AGENT_TOOL)
}

/// A wait a move may steer: its conversation, its item, the turn it runs in, and how many waits
/// its conversation had opened when it opened, which tells a later wait from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSteerableWait {
    /// The waiting conversation.
    pub(crate) thread_id: String,
    /// The wait's item id.
    pub(crate) item_id: String,
    /// The turn it runs in.
    pub(crate) turn_id: String,
    /// The count of waits its conversation had opened, this one included.
    opened_count: u64,
}

/// The waits of a session's conversations, the helpers moved out of each, and the moves whose note
/// Codex has yet to be seen taking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexHelperWaits {
    /// Each conversation's waits, by its thread id.
    conversations: HashMap<String, CodexWaitingConversation>,
    /// Each move's wait by its note's id, until Codex is seen taking the note or the wait's turn
    /// ends.
    pending_moves: HashMap<QueueItemId, CodexSteerableWait>,
}

/// One conversation's waits and the helpers moved out of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CodexWaitingConversation {
    /// The wait open on it.
    open_wait: Option<CodexOpenWait>,
    /// How many waits it has opened.
    opened_count: u64,
    /// Its helpers moved to the background, which its next wait waits on again.
    moved_helper_thread_ids: HashSet<String>,
}

/// A wait open on a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CodexOpenWait {
    /// The wait's item id.
    item_id: String,
    /// The turn it runs in.
    turn_id: String,
    /// Whether a move's note went into it, so no second move steers it.
    is_steered: bool,
}

impl CodexHelperWaits {
    /// Opens the wait `item_id` on `thread_id` in the turn `turn_id`, answering the helpers its
    /// conversation had moved to the background, which it waits on again.
    pub(crate) fn open(
        &mut self,
        thread_id: &str,
        item_id: &str,
        turn_id: &str,
    ) -> HashSet<String> {
        let conversation = self.conversations.entry(thread_id.to_owned()).or_default();
        conversation.open_wait = Some(CodexOpenWait {
            item_id: item_id.to_owned(),
            turn_id: turn_id.to_owned(),
            is_steered: false,
        });
        conversation.opened_count += 1;
        std::mem::take(&mut conversation.moved_helper_thread_ids)
    }

    /// Ends the wait `item_id` on `thread_id`, at its completion.
    pub(crate) fn end_wait(&mut self, thread_id: &str, item_id: &str) {
        if let Some(conversation) = self.conversations.get_mut(thread_id)
            && conversation
                .open_wait
                .as_ref()
                .is_some_and(|open| open.item_id == item_id)
        {
            conversation.open_wait = None;
        }
    }

    /// Ends every wait the turn `turn_id` held, and every move into it Codex was not seen taking,
    /// at its end.
    pub(crate) fn end_turn(&mut self, turn_id: &str) {
        for conversation in self.conversations.values_mut() {
            if conversation
                .open_wait
                .as_ref()
                .is_some_and(|open| open.turn_id == turn_id)
            {
                conversation.open_wait = None;
            }
        }
        self.pending_moves.retain(|_, wait| wait.turn_id != turn_id);
    }

    /// Forgets a helper's conversation once it ended: its waits and its place among the helpers
    /// moved out of its parent's.
    pub(crate) fn forget_helper(&mut self, helper_thread_id: &str) {
        self.conversations.remove(helper_thread_id);
        for conversation in self.conversations.values_mut() {
            conversation
                .moved_helper_thread_ids
                .remove(helper_thread_id);
        }
        self.pending_moves
            .retain(|_, wait| wait.thread_id != helper_thread_id);
    }

    // Remembers the helper `helper_thread_id` as moved out of `parent_thread_id`'s waits, so the
    // next wait there ends its move.
    fn remember_moved_helper(&mut self, parent_thread_id: &str, helper_thread_id: &str) {
        self.conversations
            .entry(parent_thread_id.to_owned())
            .or_default()
            .moved_helper_thread_ids
            .insert(helper_thread_id.to_owned());
    }

    // Whether a wait is open on `thread_id`.
    fn is_waiting(&self, thread_id: &str) -> bool {
        self.conversations
            .get(thread_id)
            .is_some_and(|conversation| conversation.open_wait.is_some())
    }

    /// The wait open on `thread_id` for a move to steer; `None` when no wait is open there or a
    /// move's note already went into it.
    pub(crate) fn steerable(&self, thread_id: &str) -> Option<CodexSteerableWait> {
        let conversation = self.conversations.get(thread_id)?;
        let open = conversation
            .open_wait
            .as_ref()
            .filter(|open| !open.is_steered)?;
        Some(CodexSteerableWait {
            thread_id: thread_id.to_owned(),
            item_id: open.item_id.clone(),
            turn_id: open.turn_id.clone(),
            opened_count: conversation.opened_count,
        })
    }

    /// Marks `wait` steered by the note `note_id` and holds its move until Codex is seen taking
    /// the note, so no second move steers the same wait.
    pub(crate) fn begin_move(&mut self, note_id: QueueItemId, wait: CodexSteerableWait) {
        if let Some(open) = self.open_wait_mut(&wait) {
            open.is_steered = true;
        }
        self.pending_moves.insert(note_id, wait);
    }

    /// Lets go of the move whose note `note_id` Codex did not take, so a later move may steer the
    /// same wait.
    pub(crate) fn release_move(&mut self, note_id: QueueItemId) {
        let Some(wait) = self.pending_moves.remove(&note_id) else {
            return;
        };
        if let Some(open) = self.open_wait_mut(&wait) {
            open.is_steered = false;
        }
    }

    /// Takes the wait of the move whose note `note_id` Codex took; `None` when it was already
    /// taken, let go or its turn ended.
    pub(crate) fn take_move(&mut self, note_id: QueueItemId) -> Option<CodexSteerableWait> {
        self.pending_moves.remove(&note_id)
    }

    /// Whether a wait opened on `wait`'s conversation after it, which waits on the helpers again.
    fn is_superseded(&self, wait: &CodexSteerableWait) -> bool {
        self.conversations
            .get(&wait.thread_id)
            .is_some_and(|conversation| conversation.opened_count != wait.opened_count)
    }

    // The open wait `wait` names, while it is still open.
    fn open_wait_mut(&mut self, wait: &CodexSteerableWait) -> Option<&mut CodexOpenWait> {
        self.conversations
            .get_mut(&wait.thread_id)?
            .open_wait
            .as_mut()
            .filter(|open| open.item_id == wait.item_id)
    }
}

impl CodexFrameDelivery {
    /// Opens a wait Codex started on `thread_id`, and writes the end of the move of each helper
    /// its conversation had moved to the background that is still live.
    pub(crate) async fn open_helper_wait(
        &self,
        record: &mut CodexSessionRecord,
        thread_id: &str,
        item_id: &str,
        turn_id: &str,
    ) {
        let waited_again = record
            .delivery
            .helper_waits
            .open(thread_id, item_id, turn_id);
        for helper_thread_id in waited_again {
            self.send_helper_move_row(
                record,
                &helper_thread_id,
                LateAppendableRow::AgentSubagentForegrounded,
                ITEM_STARTED_METHOD,
            )
            .await;
        }
    }

    /// Restores, after the daemon's restart, the move of each of `moved_helper_thread_ids`, the
    /// helpers the store holds in the background: one whose parent conversation already waits, by a
    /// wait the adoption's resume reported or one Codex started since, is waited on again, so the
    /// end of its move is written; any other is remembered as moved out of its parent's waits, so
    /// the parent's next wait ends the move. A helper of the older multi-agent tools is skipped.
    pub(crate) async fn restore_helper_moves(
        &self,
        record: &mut CodexSessionRecord,
        moved_helper_thread_ids: &[String],
    ) {
        for helper_thread_id in moved_helper_thread_ids {
            let Some(parent_thread_id) = record
                .delivery
                .child_run_by_thread_id
                .get(helper_thread_id)
                .filter(|child| child.multi_agent_version == CodexMultiAgentVersion::V2)
                .map(|child| child.parent_thread_id.clone())
            else {
                continue;
            };
            if record.delivery.helper_waits.is_waiting(&parent_thread_id) {
                self.send_helper_move_row(
                    record,
                    helper_thread_id,
                    LateAppendableRow::AgentSubagentForegrounded,
                    THREAD_RESUME_METHOD,
                )
                .await;
            } else {
                record
                    .delivery
                    .helper_waits
                    .remember_moved_helper(&parent_thread_id, helper_thread_id);
            }
        }
    }

    /// Records that Codex took the move whose note `note_id` steered a wait: each live helper of
    /// the waiting conversation is written as moved to the background and remembered, so the
    /// conversation's next wait ends its move. Nothing is written for a move already recorded or
    /// let go, or when a later wait opened there, since that one waits on them again.
    pub(crate) async fn record_helper_move(
        &self,
        record: &mut CodexSessionRecord,
        note_id: QueueItemId,
    ) {
        let Some(wait) = record.delivery.helper_waits.take_move(note_id) else {
            return;
        };
        if record.delivery.helper_waits.is_superseded(&wait) {
            return;
        }
        let helper_thread_ids: Vec<String> = record
            .delivery
            .child_run_by_thread_id
            .iter()
            .filter(|(_, child)| child.parent_thread_id == wait.thread_id && child.bound.is_some())
            .map(|(helper_thread_id, _)| helper_thread_id.clone())
            .collect();
        for helper_thread_id in helper_thread_ids {
            self.send_helper_move_row(
                record,
                &helper_thread_id,
                LateAppendableRow::AgentSubagentBackgrounded,
                TURN_STEER_METHOD,
            )
            .await;
            record
                .delivery
                .helper_waits
                .remember_moved_helper(&wait.thread_id, &helper_thread_id);
        }
    }

    // Writes the helper's move row `row`, under the Codex `method` it answers, on the run it was
    // started beneath; a helper no longer live, or whose start was absorbed, has none.
    async fn send_helper_move_row(
        &self,
        record: &CodexSessionRecord,
        helper_thread_id: &str,
        row: fn(SubagentLifecyclePayload) -> LateAppendableRow,
        method: &'static str,
    ) {
        let Some(child) = record.delivery.child_run_by_thread_id.get(helper_thread_id) else {
            return;
        };
        let Some(bound) = &child.bound else {
            return;
        };
        let payload = subagent_row(record, child, bound.parent_run_id, Some(bound.child_run_id));
        let delivery = InboundDelivery::SessionRow {
            binding: DeliveryBinding {
                binding_id: child.binding_id.clone(),
                operation: None,
            },
            row: row(payload),
            content: None,
        };
        self.send(record, delivery, method).await;
    }
}
