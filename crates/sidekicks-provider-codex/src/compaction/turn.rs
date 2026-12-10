//! The person's compaction on its session's task. Marked as it is asked for, so no turn the daemon
//! starts goes out before it ends, it holds each turn Codex then starts by itself, with no run,
//! since Codex marks no turn as its compaction's. The start of Codex's `preCompact` hooks or of its
//! compaction item proves a held turn the compaction's; a held turn that shows another item or
//! ends unproven is given back to run as a turn Codex started by itself, and the compaction waits
//! for its turn again, while another turn's start passes the hold to that turn, since Codex runs
//! one turn at a time. It ends on Codex's refusal, on its proven turn's end, or, with no turn
//! taken by the request deadline, in the failure of the turn it last gave back; a turn given back
//! while it still runs holds that deadline off until its own end.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::compaction_wait::CompactionTurnEnd;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::record_readers::read_non_empty_string;

use crate::app_server_protocol::{
    ERROR_METHOD, HOOK_COMPLETED_METHOD, HOOK_STARTED_METHOD, ITEM_STARTED_METHOD,
    TURN_COMPLETED_METHOD, TURN_STARTED_METHOD, WARNING_METHOD,
};
use crate::compaction::item::FrameItem;
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::frames::turns::{codex_compaction_wait_key, read_hook_stop_words};
use crate::delivery::memory::read_codex_error_message;
use crate::run::self_started_turns::interrupt_turns_spared_by_compaction;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::read_codex_object;
use crate::turn_evidence::CodexTurnStatus;

/// Codex's framing of its refusal to start a compaction, sent before any turn of it starts.
const CODEX_COMPACTION_REFUSAL_LEAD_IN: &str = "Cannot start /compact. ";

/// Codex's framing of a remote compaction's failure.
const CODEX_REMOTE_COMPACTION_FAILURE_LEAD_IN: &str = "Error running remote compact task: ";

/// The event name of Codex's `preCompact` hooks, which run at the head of its compaction turn.
const CODEX_PRE_COMPACT_HOOK: &str = "preCompact";

/// The frames a held turn is followed by.
const CODEX_COMPACTION_TURN_METHODS: [&str; 5] = [
    TURN_STARTED_METHOD,
    TURN_COMPLETED_METHOD,
    ITEM_STARTED_METHOD,
    HOOK_STARTED_METHOD,
    HOOK_COMPLETED_METHOD,
];

/// The person's compaction of a session's conversation, from its request to its turn's end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexCompaction {
    /// Asked for, waiting for its turn.
    Requested {
        /// The id its call chose, which only that call's withdrawal names.
        compaction_id: u64,
        /// The words of the final error of the turn it last gave back, which end it when no turn
        /// is taken by the request deadline.
        given_back_failure: Option<String>,
        /// The turn it gave back while that turn still ran, whose end starts the request deadline.
        running_given_back_turn: Option<String>,
    },
    /// Holding a turn Codex started by itself, not yet proven the compaction's.
    Provisional {
        /// The id of the call waiting on it, `None` once that call ended.
        call: Option<u64>,
        /// The turn.
        turn_id: String,
    },
    /// Running in the turn the start of Codex's `preCompact` hooks or compaction item proved its.
    Running {
        /// The id of the call waiting on it, `None` once that call ended.
        call: Option<u64>,
        /// The turn.
        turn_id: String,
        /// Whether its compaction item completed, which settled it `applied`.
        is_applied: bool,
        /// The words of the `preCompact` hooks that stopped it, `None` while none did.
        hook_stop_words: Option<Vec<String>>,
    },
}

/// Why a call withdraws its compaction's mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexCompactionWithdrawal {
    /// No turn was taken within the request deadline: withdrawn only while the compaction waits
    /// for its turn.
    TurnOverdue,
    /// The call was dropped, or its request was written with no answer, so Codex may still run
    /// the compaction: withdrawn while it waits for its turn, and a turn it holds stays held with
    /// no call waiting.
    CallEnded,
    /// Codex refused the request or it never reached Codex, so no compaction was queued:
    /// withdrawn whatever it holds, a held turn owed its opening as a turn Codex started by itself.
    SendFailed,
}

/// The members of a frame a held turn is followed by.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactionTurnFrame {
    thread_id: Option<String>,
    turn_id: Option<String>,
    turn: Option<CompactionFrameTurn>,
    item: Option<FrameItem>,
    // Left raw: only a pre-compact hook's run is read further.
    run: Option<Box<RawValue>>,
}

/// The member of a frame's hook run that names the hook's event.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookRunEvent {
    event_name: Option<String>,
}

/// The members of a frame's turn the hold reads.
#[derive(Default, Deserialize)]
struct CompactionFrameTurn {
    id: Option<String>,
    status: Option<String>,
    error: Option<Value>,
}

/// Gives the turn `turn_id`, which Codex started by itself on the session's conversation, to the
/// compaction waiting for its turn, held with no run; answers whether it did.
pub(crate) fn take_codex_compaction_turn(record: &mut CodexSessionRecord, turn_id: &str) -> bool {
    let Some(CodexCompaction::Requested { compaction_id, .. }) = record.delivery.compaction else {
        return false;
    };
    if record.is_turn_settled(turn_id) {
        return false;
    }
    record.delivery.compaction = Some(CodexCompaction::Provisional {
        call: Some(compaction_id),
        turn_id: turn_id.to_owned(),
    });
    true
}

/// Follows the turn the person's compaction holds through the frame `method` with `params`, read
/// before the frame is delivered. Answers a turn it gave back, whose run must open as a turn Codex
/// started by itself before that delivery.
pub(crate) fn follow_codex_compaction_turn(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) -> Option<String> {
    let is_turn_held = matches!(
        record.delivery.compaction,
        Some(CodexCompaction::Provisional { .. } | CodexCompaction::Running { .. })
    );
    if !is_turn_held || !CODEX_COMPACTION_TURN_METHODS.contains(&method) {
        return None;
    }
    let frame = read_codex_object::<CompactionTurnFrame>(params.get())?;
    if frame.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return None;
    }
    let turn = frame.turn.unwrap_or_default();
    let turn_id = frame
        .turn_id
        .or_else(|| turn.id.filter(|id| !id.is_empty()))?;
    let pre_compact_run = frame.run.filter(|run| {
        read_codex_object::<HookRunEvent>(run.get())
            .and_then(|run| run.event_name)
            .as_deref()
            == Some(CODEX_PRE_COMPACT_HOOK)
    });
    match method {
        TURN_STARTED_METHOD => {
            // Codex runs one turn at a time, so another turn's start ends the one held unproven,
            // whose own end can come later: the hold passes to the new turn.
            let (call, held) = match &record.delivery.compaction {
                Some(
                    CodexCompaction::Provisional {
                        call,
                        turn_id: held,
                    }
                    | CodexCompaction::Running {
                        call,
                        turn_id: held,
                        is_applied: false,
                        hook_stop_words: None,
                    },
                ) if *held != turn_id => (*call, held.clone()),
                Some(
                    CodexCompaction::Requested { .. }
                    | CodexCompaction::Provisional { .. }
                    | CodexCompaction::Running { .. },
                )
                | None => return None,
            };
            record.delivery.compaction = Some(CodexCompaction::Provisional { call, turn_id });
            Some(held)
        }
        TURN_COMPLETED_METHOD => {
            let (call, is_proven) = match &record.delivery.compaction {
                Some(CodexCompaction::Provisional {
                    call,
                    turn_id: held,
                }) if *held == turn_id => (*call, false),
                // An applied item, a stopping hook or a failure is the compaction's end; any
                // other end is of a turn Codex's compaction replaced.
                Some(CodexCompaction::Running {
                    call,
                    turn_id: running,
                    is_applied,
                    hook_stop_words,
                }) if *running == turn_id => (
                    *call,
                    *is_applied
                        || hook_stop_words.is_some()
                        || turn.status.as_deref().and_then(CodexTurnStatus::read)
                            == Some(CodexTurnStatus::Failed),
                ),
                Some(
                    CodexCompaction::Requested { .. }
                    | CodexCompaction::Provisional { .. }
                    | CodexCompaction::Running { .. },
                )
                | None => return None,
            };
            if is_proven {
                return None;
            }
            let failure =
                read_turn_failure(record, &turn_id, turn.error.as_ref()).map(str::to_owned);
            give_back_compaction_turn(record, call, failure, None);
            Some(turn_id)
        }
        HOOK_COMPLETED_METHOD => {
            if let Some(CodexCompaction::Running {
                turn_id: running,
                hook_stop_words,
                ..
            }) = &mut record.delivery.compaction
                && *running == turn_id
                && let Some(run) = pre_compact_run
                    .as_deref()
                    .and_then(|run| read_codex_object::<Map<String, Value>>(run.get()))
                && let Some(words) = read_hook_stop_words(&run)
            {
                hook_stop_words.get_or_insert_default().extend(words);
            }
            None
        }
        ITEM_STARTED_METHOD | HOOK_STARTED_METHOD => {
            let Some(CodexCompaction::Provisional {
                call,
                turn_id: held,
            }) = &record.delivery.compaction
            else {
                return None;
            };
            if *held != turn_id {
                return None;
            }
            let call = *call;
            let is_proof = if method == ITEM_STARTED_METHOD {
                frame.item?.is_compaction_item()
            } else if pre_compact_run.is_some() {
                true
            } else {
                // Every other hook runs on turns of any kind, so it proves nothing.
                return None;
            };
            if is_proof {
                record.delivery.compaction = Some(CodexCompaction::Running {
                    call,
                    turn_id,
                    is_applied: false,
                    hook_stop_words: None,
                });
                return None;
            }
            // The turn runs on as Codex's own, so the deadline waits for its end.
            give_back_compaction_turn(record, call, None, Some(turn_id.clone()));
            Some(turn_id)
        }
        _ => None,
    }
}

impl CodexFrameDelivery {
    /// Takes the frame `method` with `members` where it is Codex's refusal to start the
    /// compaction, which ends it `failed` in Codex's words, or a retried error of its proven
    /// turn, which draws nothing. Answers whether it took the frame, so nothing else draws it.
    pub(crate) async fn take_compaction_frame(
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
            // Codex can refuse again once it replaced the running turn, before that turn's end.
            (
                ERROR_METHOD,
                CodexCompaction::Requested { .. } | CodexCompaction::Provisional { .. },
            ) => {
                // Codex's refusal names a turn no `turn/started` announced; any other error
                // belongs to a turn Codex started, the held one or one the compaction gave back.
                let is_started_turn =
                    read_non_empty_string(members, "turnId").is_some_and(|turn_id| {
                        record.active_turn_run(turn_id).is_some()
                            || record.delivery.self_started_turn_ids.contains(turn_id)
                            || record.delivery.is_turn_taken_by_compaction(turn_id)
                            || record.is_turn_settled(turn_id)
                    });
                if is_started_turn {
                    return false;
                }
                read_codex_error_message(members.get("error")).filter(|message| !message.is_empty())
            }
            (
                WARNING_METHOD,
                CodexCompaction::Requested { .. } | CodexCompaction::Provisional { .. },
            ) => {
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
        self.settle_compaction_not_compacted(record, detail);
        // Cleared once the wait settled, so a call watching the mark reads the settle first. A
        // held turn is another one, which Codex refused beside: its run opens at the next frame.
        if let Some(CodexCompaction::Provisional { turn_id, .. }) =
            record.delivery.compaction.take()
        {
            record.delivery.self_started_turn_opening = Some(turn_id);
        }
        interrupt_turns_spared_by_compaction(record).await;
        true
    }

    /// Ends the compaction whose proven turn `turn_id` ended with `members`: `failed` in the words
    /// of the turn's error, else its last error, else the `preCompact` hooks that stopped it,
    /// unless its item settled it `applied`. Answers whether the turn was the compaction's.
    pub(crate) fn end_compaction_turn(
        &self,
        record: &CodexSessionRecord,
        turn_id: &str,
        members: &Map<String, Value>,
    ) -> bool {
        let Some(CodexCompaction::Running {
            turn_id: running,
            is_applied,
            hook_stop_words,
            ..
        }) = &record.delivery.compaction
        else {
            return false;
        };
        if running != turn_id {
            return false;
        }
        if *is_applied {
            return true;
        }
        let turn_error = members.get("turn").and_then(|turn| turn.get("error"));
        let hook_words = hook_stop_words.as_deref().unwrap_or_default().join("\n");
        let message = read_turn_failure(record, turn_id, turn_error)
            .or_else(|| Some(hook_words.as_str()).filter(|words| !words.is_empty()));
        self.settle_compaction_not_compacted(
            record,
            message.and_then(read_compaction_failure_words),
        );
        true
    }

    /// Withdraws the compaction `compaction_id` as `withdrawal` allows, past the deadline ending
    /// one whose given-back turn failed in Codex's words in those words instead. Answers whether
    /// the call let its mark go; one ended in a given-back turn's words answers `false`.
    pub(crate) async fn withdraw_compaction(
        &self,
        record: &mut CodexSessionRecord,
        compaction_id: u64,
        withdrawal: CodexCompactionWithdrawal,
    ) -> bool {
        let given_back_failure = match &mut record.delivery.compaction {
            Some(
                CodexCompaction::Provisional { call, turn_id }
                | CodexCompaction::Running { call, turn_id, .. },
            ) if *call == Some(compaction_id) => match withdrawal {
                CodexCompactionWithdrawal::TurnOverdue => return false,
                CodexCompactionWithdrawal::CallEnded => {
                    // The turn may be Codex's compaction turn, so it stays held with no call
                    // waiting.
                    *call = None;
                    return true;
                }
                CodexCompactionWithdrawal::SendFailed => {
                    // Its run opens at the next frame, before that frame reaches the run engine.
                    record.delivery.self_started_turn_opening = Some(turn_id.clone());
                    None
                }
            },
            Some(CodexCompaction::Requested {
                compaction_id: marked,
                given_back_failure,
                ..
            }) if *marked == compaction_id => given_back_failure.take(),
            Some(
                CodexCompaction::Requested { .. }
                | CodexCompaction::Provisional { .. }
                | CodexCompaction::Running { .. },
            )
            | None => return false,
        };
        let failure =
            given_back_failure.filter(|_| withdrawal == CodexCompactionWithdrawal::TurnOverdue);
        if let Some(words) = &failure {
            // Settled before the mark clears, so the call reads the settle.
            self.settle_compaction_not_compacted(record, read_compaction_failure_words(words));
        }
        record.delivery.compaction = None;
        interrupt_turns_spared_by_compaction(record).await;
        failure.is_none()
    }

    // Settles the session's compaction wait as a turn's end without the compaction frame, in
    // Codex's words `detail`.
    fn settle_compaction_not_compacted(
        &self,
        record: &CodexSessionRecord,
        detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    ) {
        self.dependencies.pending_compactions.observe_turn_end(
            &codex_compaction_wait_key(record, &record.thread_id),
            CompactionTurnEnd {
                is_nothing_to_compact: false,
                detail,
            },
        );
    }
}

// Gives back the turn the compaction holds: the compaction waits for its turn again, with
// `given_back_failure` and the turn where it still runs, while its call waits, and its mark clears
// with none waiting.
fn give_back_compaction_turn(
    record: &mut CodexSessionRecord,
    call: Option<u64>,
    given_back_failure: Option<String>,
    running_given_back_turn: Option<String>,
) {
    record.delivery.compaction = call.map(|compaction_id| CodexCompaction::Requested {
        compaction_id,
        given_back_failure,
        running_given_back_turn,
    });
}

// The words of the failure of the turn `turn_id`: its own error's, `turn_error`, else its last
// error's.
fn read_turn_failure<'reading>(
    record: &'reading CodexSessionRecord,
    turn_id: &str,
    turn_error: Option<&'reading Value>,
) -> Option<&'reading str> {
    [
        read_codex_error_message(turn_error),
        record
            .delivery
            .final_error_by_turn_id
            .get(turn_id)
            .map(|error| error.message.as_str()),
    ]
    .into_iter()
    .flatten()
    .find(|message| !message.is_empty())
}

// The words of a failed compaction turn, a remote compaction's framing taken off.
fn read_compaction_failure_words(
    message: &str,
) -> Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    read_provider_words(
        message
            .strip_prefix(CODEX_REMOTE_COMPACTION_FAILURE_LEAD_IN)
            .unwrap_or(message),
    )
}
