//! The hand-back of a turn too long for the context window: once its run has failed, each of the
//! person's messages that turn took goes back to them as a failed send, and where the provider cut
//! the turn back out of its conversation the run is rolled back to before it in the same write. The
//! moves never wait on the rollback: one that cannot be written leaves them written alone. A run's
//! end settles it, and the start settles again each one a crash or a refused write left since its
//! session's last completed lead turn.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::hand_back::QueueItemHandBackReason;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::checkpoints::store::Checkpoint;
use sidekicks_session::queue_store::{QueueItemRecord, RecordedQueueItemState};
use sidekicks_session::run::read::read_run_failure_cause;
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_store::events::session::read::session_read_bound;

use super::QueueRunLifecycle;
use crate::delivery::run_end::hand_back_companions;
use crate::error::QueueError;
use crate::recorder::QueueRecordError;
use crate::service::undo::ConversationCutError;
use crate::service::undo::cut_before;
use crate::service::undo::reach::refused_turn::read_refused_turn;

pub(crate) mod refused_runs;

// What a failed run's hand-back writes: the messages it hands back and, where the provider cut the
// turn out of its conversation and no rollback of the run follows the failure yet, the checkpoint
// the run goes back to before.
struct RefusedTurn {
    items: Vec<QueueItemRecord>,
    cut_at: Option<Checkpoint>,
}

impl QueueRunLifecycle {
    /// Under `hold`: hands back the messages of `run_id`'s turn its provider refused as too long
    /// for the context window, where the run's failure names one. A refused read or write is
    /// written to the service log at error level, and settled again at the next start.
    pub(crate) async fn settle_hand_back(&self, hold: &KeyHold<'_, SessionId>, run_id: RunId) {
        let session_id = *hold.key();
        if let Err(error) = self.hand_back(hold, run_id).await {
            tracing::error!(
                session_id = %session_id,
                run_id = %run_id,
                error = &error as &(dyn Error + 'static),
                "the messages of a turn too long for the context window were not handed back"
            );
        }
    }

    /// Under `hold`: reads what `run_id`'s failure hands back and writes it, the moves with the
    /// run's rollback to before the turn where the provider cut it, else, or where the rollback is
    /// refused, alone; nothing where no message of the turn still reads taken and no rollback is
    /// owed. Fails as the read or the moves' write fails.
    pub(crate) async fn hand_back(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let session_id = *hold.key();
        let Some(refused) = self.read_refused_turn(session_id, run_id).await? else {
            return Ok(());
        };
        if let Some(checkpoint) = &refused.cut_at {
            let append_hold = SESSION_APPEND_LOCK.acquire(session_id).await;
            let rolled_back = self
                .deps
                .engine
                .roll_back(
                    cut_before(checkpoint),
                    Vec::new(),
                    companions_of(&refused.items)?,
                    &append_hold,
                )
                .await;
            match rolled_back {
                Ok(_) => {
                    self.deps.recorder.raise_committed(&refused.items, false);
                    return Ok(());
                }
                Err(error) => tracing::error!(
                    session_id = %session_id,
                    run_id = %run_id,
                    error = &error as &(dyn Error + 'static),
                    "the rollback of a turn too long for the context window was not written, so \
                     its messages are handed back without it"
                ),
            }
        }
        if refused.items.is_empty() {
            return Ok(());
        }
        self.deps
            .recorder
            .record_ends(companions_of(&refused.items)?)
            .await
            .map_err(QueueError::from)?;
        self.deps.recorder.raise_committed(&refused.items, false);
        Ok(())
    }

    // The messages of `run_id`'s refused turn that still read taken, with the checkpoint its
    // rollback goes back to before where the provider cut the turn and no rollback of the run
    // follows the failure yet; `None` where the run's failure names no turn too long for the
    // context window, or where nothing is owed.
    async fn read_refused_turn(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Option<RefusedTurn>, QueueError> {
        let read_damaged = Arc::clone(&self.deps.read_damaged_from_sequence);
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| -> Result<_, QueueError> {
                let read_bound = session_read_bound(&*read_damaged, &session_id, None);
                let cause = read_run_failure_cause(reader, &session_id, &run_id, read_bound)
                    .map_err(QueueError::from)?;
                let Some(RunFailureCause::ContextWindowExceeded {
                    conversation_failure,
                    ..
                }) = cause
                else {
                    return Ok(None);
                };
                let Some(turn) = read_refused_turn(reader, &*read_damaged, session_id, run_id)
                    .map_err(refused_turn_error)?
                else {
                    return Ok(None);
                };
                let is_rolled_back = refused_runs::is_rolled_back_after_failure(
                    reader,
                    &*read_damaged,
                    session_id,
                    run_id,
                )
                .map_err(QueueError::from)?;
                let items: Vec<QueueItemRecord> = turn
                    .messages
                    .into_iter()
                    .filter(|item| item.state == RecordedQueueItemState::Admitted)
                    .collect();
                let cut_at =
                    (conversation_failure.is_none() && !is_rolled_back).then_some(turn.checkpoint);
                if items.is_empty() && cut_at.is_none() {
                    return Ok(None);
                }
                Ok(Some(RefusedTurn { items, cut_at }))
            })
            .await
    }
}

// The queue's error for a failed read of a refused turn's messages, a read's own failure as itself.
fn refused_turn_error(error: ConversationCutError) -> QueueError {
    match error {
        ConversationCutError::Queue(error) => error,
        other @ (ConversationCutError::NoCheckpoint { .. }
        | ConversationCutError::Superseded
        | ConversationCutError::Rollback(_)
        | ConversationCutError::MessageNotQueued
        | ConversationCutError::TurnOpen { .. }
        | ConversationCutError::CompanionRefused { .. }
        | ConversationCutError::CutPastPoint
        | ConversationCutError::NoLiveBinding
        | ConversationCutError::Fence(_)
        | ConversationCutError::Unrecorded(_)
        | ConversationCutError::ForkUnrecorded(_)) => QueueError::RefusedTurn(Box::new(other)),
    }
}

/// The moves of `items` to handed back, too long for the context window, with their events, for
/// one write. Fails when an item's event cannot be drafted.
pub(crate) fn companions_of(items: &[QueueItemRecord]) -> Result<RunWriteCompanions, QueueError> {
    hand_back_companions(
        items,
        &QueueItemHandBackReason::ContextWindowExceeded {},
        &WireInstant::now(),
    )
    .map_err(QueueRecordError::from)
    .map_err(QueueError::from)
}
