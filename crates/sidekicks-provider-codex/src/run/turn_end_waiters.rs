//! Waiting on a session's turns: an undo, a faster-model retry, a start, a goal set or clear and
//! `Allow once` wait, after the daemon sent `turn/interrupt`, which Codex answers on acceptance,
//! for the turn's `turn/completed`, a start also for the person's compaction to end, a fork onto a
//! changed config for the session to go idle, and the person's compaction for a turn to take and
//! for a taken turn to be given back, and for a turn given back while it ran to end.
//! The waits live beside the record on the session's task, which settles them after each frame.
//! A wait given a deadline ends with it, so a turn that never ends or starts holds nothing
//! forever; a wait for the session to go idle may go without one, and a compaction's wait for its
//! turn's give-back always does, its call ending with the compaction's own wait instead.
//! A turn its service dropped ends the wait as not ended, and a session's close refuses it.

use std::sync::OnceLock;
use std::time::Duration;

use sidekicks_contracts::session::id::SessionId;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::compaction::turn::CodexCompaction;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;

/// What one wait waits for on a session's record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexTurnWait {
    /// The turn `turn_id` to end: neither live, nor stopped by the daemon and still ending, nor
    /// started by Codex with no run, nor held by the person's compaction.
    End {
        /// The turn.
        turn_id: String,
    },
    /// No turn the daemon is stopping still ending, none Codex started running with no run, and no
    /// compaction of the person's asked for or running.
    StoppedTurns,
    /// A turn owned by a run, excluding the person's compaction and failed openings.
    TurnInFlight,
    /// No turn to run, start, still end or open its run, so the session is idle.
    Idle,
    /// The session can leave its service without interrupting background work.
    Movable,
    /// The person's compaction `compaction_id` no longer waiting for its turn: it holds one, or
    /// it ended.
    CompactionTurnTaken {
        /// The compaction's id.
        compaction_id: u64,
    },
    /// The person's compaction `compaction_id` waiting for its turn again, the turn it held given
    /// back. Never answered once the compaction ended, since the session's task settles its wait
    /// before it clears the mark.
    CompactionTurnGivenBack {
        /// The compaction's id.
        compaction_id: u64,
    },
    /// No turn the person's compaction `compaction_id` gave back while it ran still running, so
    /// its wait for a turn starts its deadline at that turn's end.
    CompactionGivenBackTurnEnded {
        /// The compaction's id.
        compaction_id: u64,
    },
}

/// How a record stopped being its session's: the session closed, or it goes on without the record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexRecordExit {
    /// The session closed.
    SessionClosed,
    /// The session goes on: the record was replaced, let go, or its service is gone.
    SessionContinues,
    /// The idle record yields its native files without stopping any command.
    Transfer,
    /// Recovery failed. No close was requested for the commands still running.
    ResumeRefused,
}

/// A wait's answer: `true` once what it waits for happened, `false` when it was dropped unended.
pub(crate) type CodexTurnWaitAnswer = Result<bool, CodexError>;

/// The waits on one session's turns, kept on its task beside its record.
#[derive(Default)]
pub(crate) struct CodexTurnEndWaiters {
    waiters: Vec<(CodexTurnWait, oneshot::Sender<CodexTurnWaitAnswer>)>,
}

/// One bound on every wait of one act: its clock starts at the first wait that has something to
/// wait for, so the bounds of several waits never add up.
#[derive(Clone)]
pub(crate) struct CodexTurnEndDeadline {
    timeout: Duration,
    at: OnceLock<Instant>,
}

impl CodexTurnEndWaiters {
    /// Registers `wait` on `record`, answered at once when nothing is owed; the caller awaits the
    /// answer under a [`CodexTurnEndDeadline`].
    pub(crate) fn wait(
        &mut self,
        record: &CodexSessionRecord,
        wait: CodexTurnWait,
    ) -> oneshot::Receiver<CodexTurnWaitAnswer> {
        let (answer, answered) = oneshot::channel();
        if let Some(result) = wait.settled(record) {
            let _unheard = answer.send(result);
        } else {
            self.waiters.push((wait, answer));
        }
        answered
    }

    /// Answers every wait no longer owed on `record`, and drops those whose caller stopped waiting.
    pub(crate) fn settle(&mut self, record: &CodexSessionRecord) {
        let mut owed = Vec::with_capacity(self.waiters.len());
        for (wait, answer) in self.waiters.drain(..) {
            if answer.is_closed() {
                continue;
            }
            if let Some(result) = wait.settled(record) {
                let _unheard = answer.send(result);
            } else {
                owed.push((wait, answer));
            }
        }
        self.waiters = owed;
    }

    /// Ends every wait on the session's turns, which were dropped unended: refused with
    /// `CodexError::SessionClosed` when the session closed, else answered as not ended.
    pub(crate) fn abandon(&mut self, session_id: SessionId, exit: CodexRecordExit) {
        for (_, answer) in self.waiters.drain(..) {
            let _unheard = answer.send(match exit {
                CodexRecordExit::SessionClosed => Err(CodexError::SessionClosed { session_id }),
                CodexRecordExit::SessionContinues
                | CodexRecordExit::Transfer
                | CodexRecordExit::ResumeRefused => Ok(false),
            });
        }
    }
}

impl CodexTurnEndDeadline {
    /// A deadline of `timeout`.
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            at: OnceLock::new(),
        }
    }

    /// A deadline of the request deadline, for a wait with no act of its own to share one.
    pub(crate) fn for_request() -> Self {
        Self::new(CODEX_REQUEST_TIMEOUT)
    }

    /// Awaits `answered` until the deadline: `false` once it passed, or when the session's task
    /// dropped the wait. Fails as the wait does, with `CodexError::SessionClosed` on a close.
    pub(crate) async fn bound(
        &self,
        mut answered: oneshot::Receiver<CodexTurnWaitAnswer>,
    ) -> CodexTurnWaitAnswer {
        // An answer already there starts no clock.
        if let Ok(answer) = answered.try_recv() {
            return answer;
        }
        match tokio::time::timeout_at(self.at(), answered).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) | Err(_) => Ok(false),
        }
    }

    /// The time left before the deadline, for a request one act sends within it; the clock starts
    /// now where no wait started it.
    pub(crate) fn remaining(&self) -> Duration {
        self.at().saturating_duration_since(Instant::now())
    }

    /// The same absolute limit for queue admission and all subsequent waits.
    pub(crate) fn at(&self) -> Instant {
        *self.at.get_or_init(|| Instant::now() + self.timeout)
    }
}

impl CodexTurnWait {
    // None while the record still owes the wait.
    fn settled(&self, record: &CodexSessionRecord) -> Option<CodexTurnWaitAnswer> {
        let owed = match self {
            Self::End { turn_id } => {
                record.active_turn_run(turn_id).is_some()
                    || record.ending_turn_ids().contains(&turn_id.as_str())
                    || record.delivery.unowned_turn_ids.contains(turn_id)
                    || record.delivery.is_turn_taken_by_compaction(turn_id)
            }
            Self::StoppedTurns => {
                !record.ending_turn_ids().is_empty()
                    || !record.delivery.unowned_turn_ids.is_empty()
                    || record.delivery.compaction.is_some()
            }
            Self::TurnInFlight => {
                // A turn the provider has announced is still opening until its
                // run takes it. A refused opening is being interrupted.
                if record.active_turns.is_empty() && !record.delivery.unowned_turn_ids.is_empty() {
                    return Some(Err(CodexError::SessionTurnInFlight {
                        session_id: record.session_id,
                    }));
                }
                record.active_turns.is_empty()
            }
            Self::Idle => record.is_turn_in_flight(None),
            Self::Movable => record.is_move_held(),
            Self::CompactionTurnTaken { compaction_id } => {
                is_compaction_waiting_for_turn(record, *compaction_id)
            }
            Self::CompactionTurnGivenBack { compaction_id } => {
                !is_compaction_waiting_for_turn(record, *compaction_id)
            }
            Self::CompactionGivenBackTurnEnded { compaction_id } => {
                match &record.delivery.compaction {
                    Some(CodexCompaction::Requested {
                        compaction_id: marked,
                        running_given_back_turn: Some(turn_id),
                        ..
                    }) if marked == compaction_id => Self::End {
                        turn_id: turn_id.clone(),
                    }
                    .settled(record)
                    .is_none(),
                    Some(
                        CodexCompaction::Requested { .. }
                        | CodexCompaction::Provisional { .. }
                        | CodexCompaction::Running { .. },
                    )
                    | None => false,
                }
            }
        };
        (!owed).then_some(Ok(true))
    }
}

// Whether the person's compaction `compaction_id` waits for its turn on `record`.
fn is_compaction_waiting_for_turn(record: &CodexSessionRecord, compaction_id: u64) -> bool {
    matches!(
        &record.delivery.compaction,
        Some(CodexCompaction::Requested { compaction_id: marked, .. }) if *marked == compaction_id
    )
}
