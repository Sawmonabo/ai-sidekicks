//! Parent activity can corroborate a missed child terminal. Only a completed
//! V2 activity names the child's turn. Other IDs belong to calls on the sender.

use futures::future::join_all;
use serde_json::value::to_raw_value;
use serde_json::{Map, Value, json};
use sidekicks_provider::record_readers::read_non_empty_string;
use tokio::time::{Instant, timeout_at};

use super::CODEX_HELPER_READ_TIMEOUT;
use crate::app_server_protocol::{COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, SUB_AGENT_ACTIVITY_ITEM_TYPE};
use crate::delivery::rows::{item_type, read_codex_frame_item};
use crate::session::history::{CodexListedTurn, read_codex_newest_turn};
use crate::session::owed_turn_ends::read_codex_listed_turn;
use crate::session::state::CodexSessionRecord;
use crate::turn_evidence::CodexTurnStatus;

/// What an activity item on another thread says about the recipient.
pub(crate) struct HelperEnding<'a> {
    /// The recipient's conversation.
    pub(crate) thread: &'a str,
    /// A child turn id, never the enclosing turn or the interrupt call.
    pub(crate) turn: Option<&'a str>,
    /// The reported outcome. A missing child is not proof that its turn failed.
    pub(crate) status: &'a str,
}

/// Read terminal signals from a completed live or recorded tool item.
pub(crate) fn helper_endings(item: &Map<String, Value>) -> Vec<HelperEnding<'_>> {
    match item_type(item) {
        Some(SUB_AGENT_ACTIVITY_ITEM_TYPE) => {
            let Some(thread) = read_non_empty_string(item, "agentThreadId") else {
                return Vec::new();
            };
            let Some(status @ ("completed" | "interrupted")) = read_non_empty_string(item, "kind")
            else {
                return Vec::new();
            };
            let turn = read_non_empty_string(item, "id")
                .filter(|_| status == "completed")
                .and_then(|id| id.strip_prefix("subagent-completed-"))
                .filter(|id| !id.trim().is_empty());
            vec![HelperEnding {
                thread,
                turn,
                status,
            }]
        }
        Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE) => {
            let Some(states) = item.get("agentsStates").and_then(Value::as_object) else {
                return Vec::new();
            };
            states
                .iter()
                .filter_map(|(thread, state)| {
                    let status = state.get("status")?.as_str()?;
                    matches!(
                        status,
                        "interrupted" | "completed" | "errored" | "shutdown" | "notFound"
                    )
                    .then_some(HelperEnding {
                        thread,
                        turn: None,
                        status,
                    })
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// A bound helper turn to settle through the same path as a listed end on resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelperTurnEnd {
    thread: String,
    turn: String,
    confirmed: bool,
}

impl HelperTurnEnd {
    /// Only an observed child turn on this session can be a candidate.
    pub(crate) fn candidates(
        record: &CodexSessionRecord,
        members: &Map<String, Value>,
    ) -> Vec<Self> {
        let Some(item) = read_codex_frame_item(members) else {
            return Vec::new();
        };
        let Some(sender) = read_non_empty_string(members, "threadId") else {
            return Vec::new();
        };
        if read_non_empty_string(item, "senderThreadId").is_some_and(|id| id != sender) {
            return Vec::new();
        }
        helper_endings(item)
            .into_iter()
            .filter_map(|ending| {
                let child = record.delivery.child_run_by_thread_id.get(ending.thread)?;
                child.bound.as_ref()?;
                let turn = child.hook_turn_id.as_deref()?;
                if ending.thread == sender
                    || ending
                        .turn
                        .is_some_and(|id| id != turn || child.parent_thread_id != sender)
                {
                    return None;
                }
                Some(Self {
                    thread: ending.thread.to_owned(),
                    turn: turn.to_owned(),
                    confirmed: ending.status == "completed" && ending.turn.is_some(),
                })
            })
            .collect()
    }

    /// The session task owns the checks. No socket reader waits for its own RPC.
    /// Bound simultaneous reads and the time one item can keep the session waiting.
    pub(crate) async fn verified(
        record: &CodexSessionRecord,
        candidates: Vec<Self>,
    ) -> Vec<(String, CodexListedTurn)> {
        let mut verified = Vec::new();
        let deadline = Instant::now() + CODEX_HELPER_READ_TIMEOUT;
        for group in candidates.chunks(8) {
            let mut reads = Vec::with_capacity(group.len());
            for end in group {
                reads.push(end.verify(record, deadline));
            }
            verified.extend(join_all(reads).await.into_iter().flatten());
        }
        verified
    }

    async fn verify(
        &self,
        record: &CodexSessionRecord,
        deadline: Instant,
    ) -> Option<(String, CodexListedTurn)> {
        if self.confirmed {
            let turn = to_raw_value(&json!({"id": self.turn, "status": "completed"})).ok()?;
            return Some((
                self.thread.clone(),
                CodexListedTurn {
                    id: self.turn.clone(),
                    turn,
                },
            ));
        }
        if Instant::now() >= deadline {
            return None;
        }
        let connection = record.service.connection().ok()?;
        let read = read_codex_newest_turn(&connection, &self.thread);
        let listed = match timeout_at(deadline, read).await {
            Ok(Ok(Some(listed))) => listed,
            Ok(Ok(None)) => return None,
            Ok(Err(_)) | Err(_) => {
                tracing::warn!(
                    session_id = %record.session_id,
                    "Codex helper turn could not be verified"
                );
                return None;
            }
        };
        if listed.id != self.turn
            || !read_codex_listed_turn(&listed.turn)
                .status
                .is_some_and(CodexTurnStatus::is_terminal)
        {
            return None;
        }
        Some((self.thread.clone(), listed))
    }
}
