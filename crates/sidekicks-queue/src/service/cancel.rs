//! A person's removal of a waiting message, or of an item that reads not delivered, and the
//! settle every cancel of a waiting message shares: a queued run left with no message to start
//! with ends `stopped` in the same write.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::refusals::AgentQueueItemChangeRefusedReason;
use sidekicks_contracts::run::queue::{
    AgentQueueItemCancelRequest, AgentQueueItemCancelResponse, AgentQueueItemCanceledState,
    QueueItemId,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::draft_store::edited_message_statement;
use sidekicks_session::queue_store::{
    QueueItemOutcome, QueueItemReader, QueueItemRecord, QueueMessageBody, RecordedQueueItemState,
};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::RunQueue;
use super::withdrawal::CancelOutcome;
use crate::delivery::QueueWithdrawal;
use crate::error::QueueError;
use crate::read;
use crate::refusals::{
    UnreturnedReason, change_refused, left_queue_refusal, queue_item_not_found, unreturned_refusal,
};

impl RunQueue {
    /// Removes a waiting message or an item that reads not delivered, so nothing reaches the
    /// agent, ending a queued run left with no message `stopped` in the same write. Refuses an
    /// item the queue does not hold, one the agent has taken, one its provider did not give back,
    /// and a hand-off's seed (`handOffSeed`).
    pub async fn cancel(
        &self,
        request: AgentQueueItemCancelRequest,
    ) -> Result<AgentQueueItemCancelResponse, QueueError> {
        let item_id = request.queue_item_id;
        let canceled = AgentQueueItemCancelResponse {
            queue_item_id: item_id,
            state: AgentQueueItemCanceledState::Value,
        };
        if request.child_handle.is_none()
            && !request.return_to_draft
            && let Some(session) = self.admission.quota.session_for(item_id)
            && self.cancel_quota(session, Some(item_id)).await?
        {
            return Ok(canceled);
        }
        let found = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    QueueItemReader::new(reader)
                        .get_in_queue(&item_id, request.child_handle.as_ref())?,
                )
            })
            .await?
            .ok_or_else(|| queue_item_not_found(item_id))?;
        let session_id = found.session_id;
        let hold = self.session_lock.hold_checked(session_id).await?;
        // A purge of the session while the removal waited took its rows.
        let item = read::item::<QueueError>(&self.pool, item_id)
            .await?
            .ok_or_else(|| queue_item_not_found(item_id))?;
        if item.body.is_hand_off_seed() {
            return Err(change_refused(
                AgentQueueItemChangeRefusedReason::HandOffSeed,
                &format!("Only ending the hand-off cancels its seed {}", item.id),
            )
            .into());
        }
        match item.state {
            RecordedQueueItemState::Queued if request.return_to_draft => {
                return Err(queue_item_not_found(item_id).into());
            }
            RecordedQueueItemState::Queued => {}
            // An item read not delivered is canceled with its hand kept.
            RecordedQueueItemState::NotDelivered { .. } => {
                let returned = if request.return_to_draft {
                    Some(
                        item.person_message()
                            .ok_or_else(|| queue_item_not_found(item_id))?,
                    )
                } else {
                    None
                };
                return match self.cancel_undelivered(&item, returned).await? {
                    CancelOutcome::Canceled => Ok(canceled),
                    CancelOutcome::Taken => {
                        Err(unreturned_refusal(item.id, UnreturnedReason::Taken).into())
                    }
                };
            }
            RecordedQueueItemState::Admitted
            | RecordedQueueItemState::Superseded
            | RecordedQueueItemState::Canceled
            | RecordedQueueItemState::HandedBack { .. } => {
                return Err(left_queue_refusal(&item).into());
            }
        }
        let withdrawal = self
            .delivery
            .take_back(&hold, std::slice::from_ref(&item), None)
            .await?
            .get(&item.id)
            .copied()
            .unwrap_or(QueueWithdrawal::Unreturned(UnreturnedReason::Taken));
        if let QueueWithdrawal::Unreturned(reason) = withdrawal {
            return Err(unreturned_refusal(item.id, reason).into());
        }
        self.settle_canceled(&hold, item).await?;
        Ok(canceled)
    }

    // Settles `item`, waiting and given back by its provider, canceled: removing the last message
    // of a run that has not started ends that run `stopped` in the same write, and a lead message
    // no longer holds back its interrupted run's continue. Called under `hold`.
    pub(super) async fn settle_canceled(
        &self,
        hold: &KeyHold<'_, SessionId>,
        item: QueueItemRecord,
    ) -> Result<(), QueueError> {
        let run_id = item.target_run_id;
        let is_last_of_queued_run = match run_id {
            Some(run_id) => self.is_queued_run_emptied_by(run_id, &[item.id]).await?,
            None => false,
        };
        match run_id {
            Some(run_id) if is_last_of_queued_run => {
                self.admission
                    .stop_emptied_run(
                        hold,
                        run_id,
                        vec![(item, QueueItemOutcome::Canceled)],
                        Vec::new(),
                    )
                    .await?;
            }
            _ => {
                let is_lead = item.goes_to_lead();
                self.recorder
                    .record_outcome(&item, QueueItemOutcome::Canceled, &WireInstant::now())
                    .await?;
                self.delivery.forget(&[item.id]);
                // A message the provider kept no longer holds back the interrupted run's continue.
                if let Some(run_id) = run_id.filter(|_| is_lead) {
                    self.lifecycle
                        .continue_interrupted_run(hold, run_id)
                        .await?;
                }
            }
        }
        Ok(())
    }

    // Cancels `item`, read not delivered, so no retry sends it again. Its hand is kept, so a
    // provider's late answer for it still settles; a late admission that lands first answers it
    // taken. Fails as the write fails, or when a refused write re-reads as neither.
    pub(super) async fn cancel_undelivered(
        &self,
        item: &QueueItemRecord,
        returned: Option<&QueueMessageBody>,
    ) -> Result<CancelOutcome, QueueError> {
        let now = WireInstant::now();
        let draft = returned.map(|message| edited_message_statement(item, message, &now));
        let write = self.recorder.record_undelivered_cancel(item, &now, draft);
        let Some(result) = self
            .delivery
            .change_undelivered(item.session_id, item.id, write)
            .await
        else {
            return Ok(CancelOutcome::Taken);
        };
        let Err(error) = result else {
            return Ok(CancelOutcome::Canceled);
        };
        if !error.is_refused() {
            return Err(error.into());
        }
        match read::item::<QueueError>(&self.pool, item.id)
            .await?
            .map(|current| current.state)
        {
            Some(RecordedQueueItemState::Admitted) => Ok(CancelOutcome::Taken),
            Some(RecordedQueueItemState::Canceled) if returned.is_none() => {
                Ok(CancelOutcome::Canceled)
            }
            Some(
                RecordedQueueItemState::Canceled
                | RecordedQueueItemState::Queued
                | RecordedQueueItemState::NotDelivered { .. }
                | RecordedQueueItemState::Superseded
                | RecordedQueueItemState::HandedBack { .. },
            )
            | None => Err(error.into()),
        }
    }

    // Whether removing `removed` leaves the queued run `run_id` with no message to start with.
    pub(super) async fn is_queued_run_emptied_by(
        &self,
        run_id: RunId,
        removed: &[QueueItemId],
    ) -> Result<bool, QueueError> {
        if read::run_state(&self.pool, run_id).await? != Some(RunState::Queued) {
            return Ok(false);
        }
        let waiting = self.admission.read_waiting(run_id).await?;
        Ok(waiting.iter().all(|item| removed.contains(&item.id)))
    }
}
