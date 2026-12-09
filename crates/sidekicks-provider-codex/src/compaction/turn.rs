//! The person's compaction on its session's task: marked as it is asked for, so no turn the daemon
//! starts goes out before it ends; given the first turn Codex then starts by itself, which no run
//! takes; and ended by Codex's refusal to start it or by its turn's end, with Codex's own words.

use serde_json::{Map, Value};
use sidekicks_provider::compaction_wait::CompactionTurnEnd;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::record_readers::read_non_empty_string;

use crate::app_server_protocol::{ERROR_METHOD, WARNING_METHOD};
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::frames::turns::codex_compaction_wait_key;
use crate::delivery::memory::{CodexDeliveryMemory, read_codex_error_message};
use crate::session::state::CodexSessionRecord;

/// Codex's framing of its refusal to start a compaction, sent before any turn of it starts.
const CODEX_COMPACTION_REFUSAL_LEAD_IN: &str = "Cannot start /compact. ";

/// Codex's framing of a remote compaction's failure.
const CODEX_REMOTE_COMPACTION_FAILURE_LEAD_IN: &str = "Error running remote compact task: ";

/// The person's compaction of a session's conversation, from its request to its turn's end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexCompaction {
    /// Asked for, its turn not started yet.
    Requested {
        /// The id its call chose, which only that call's withdrawal names.
        compaction_id: u64,
    },
    /// Running in the turn Codex started for it.
    Running {
        /// The turn.
        turn_id: String,
    },
}

/// Gives the turn `turn_id`, which Codex started by itself on the session's conversation, to the
/// compaction waiting for its turn, so no run opens for it; answers whether it did.
pub(crate) fn take_codex_compaction_turn(record: &mut CodexSessionRecord, turn_id: &str) -> bool {
    if !matches!(
        record.delivery.compaction,
        Some(CodexCompaction::Requested { .. })
    ) || record.is_turn_settled(turn_id)
    {
        return false;
    }
    record.delivery.compaction = Some(CodexCompaction::Running {
        turn_id: turn_id.to_owned(),
    });
    true
}

/// Withdraws the compaction `compaction_id` while Codex has not started its turn; answers whether
/// it did, `false` once its turn started or for any other compaction's mark.
pub(crate) fn withdraw_codex_compaction(
    memory: &mut CodexDeliveryMemory,
    compaction_id: u64,
) -> bool {
    if memory.compaction != Some(CodexCompaction::Requested { compaction_id }) {
        return false;
    }
    memory.compaction = None;
    true
}

impl CodexFrameDelivery {
    /// Takes the frame `method` with `members` where it is the compaction's. Codex's refusal to
    /// start it, a `warning` on the session's conversation in Codex's refusal words or a final
    /// `error` there before its turn started, ends it `failed` with Codex's reason; the wait ends
    /// as a turn's end without the compaction frame ends it, so its diagnostic reads that way
    /// though no turn ran. An error Codex retries in its turn draws nothing. Answers whether the
    /// frame was taken, so nothing else draws it.
    pub(crate) fn take_compaction_frame(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
    ) -> bool {
        let Some(compaction) = &record.delivery.compaction else {
            return false;
        };
        if read_non_empty_string(members, "threadId") != Some(record.thread_id.as_str()) {
            return false;
        }
        let is_retried = members.get("willRetry").and_then(Value::as_bool) == Some(true);
        let reason = match (method, compaction) {
            (ERROR_METHOD, _) if is_retried => {
                return read_non_empty_string(members, "turnId")
                    .is_some_and(|turn_id| record.delivery.is_compaction_turn(turn_id));
            }
            (ERROR_METHOD, CodexCompaction::Requested { .. }) => {
                read_codex_error_message(members.get("error")).filter(|message| !message.is_empty())
            }
            (WARNING_METHOD, CodexCompaction::Requested { .. }) => {
                let message = read_non_empty_string(members, "message");
                // Any other warning, such as a transport's fallback, is no refusal.
                let is_refusal = message
                    .is_some_and(|message| message.starts_with(CODEX_COMPACTION_REFUSAL_LEAD_IN));
                if !is_refusal {
                    return false;
                }
                message
            }
            _ => return false,
        };
        let detail = reason
            .map(|reason| {
                reason
                    .strip_prefix(CODEX_COMPACTION_REFUSAL_LEAD_IN)
                    .unwrap_or(reason)
            })
            .and_then(read_provider_words);
        self.dependencies.pending_compactions.observe_turn_end(
            &codex_compaction_wait_key(record, &record.thread_id),
            CompactionTurnEnd {
                is_nothing_to_compact: false,
                detail,
            },
        );
        record.delivery.compaction = None;
        true
    }

    /// Ends the compaction running in the turn `turn_id` of the session's conversation, which
    /// ended with `members`: one that applied settled at its item's completion, so this end is
    /// `failed`, with the words of the turn's error, else of its last error. Answers whether the
    /// turn was the compaction's; its end, through the turn's forgetting, clears the mark.
    pub(crate) fn end_compaction_turn(
        &self,
        record: &CodexSessionRecord,
        turn_id: &str,
        members: &Map<String, Value>,
    ) -> bool {
        if !record.delivery.is_compaction_turn(turn_id) {
            return false;
        }
        let turn_error = members.get("turn").and_then(|turn| turn.get("error"));
        let message = read_codex_error_message(turn_error)
            .filter(|message| !message.is_empty())
            .or_else(|| {
                record
                    .delivery
                    .final_error_by_turn_id
                    .get(turn_id)
                    .map(|error| error.message.as_str())
            });
        let detail = message
            .map(|message| {
                message
                    .strip_prefix(CODEX_REMOTE_COMPACTION_FAILURE_LEAD_IN)
                    .unwrap_or(message)
            })
            .and_then(read_provider_words);
        self.dependencies.pending_compactions.observe_turn_end(
            &codex_compaction_wait_key(record, &record.thread_id),
            CompactionTurnEnd {
                is_nothing_to_compact: false,
                detail,
            },
        );
        true
    }
}
