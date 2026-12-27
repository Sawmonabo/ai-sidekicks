//! The take-back ahead of a change: each handed message is withdrawn from its provider on the
//! session's chain within [`WITHDRAW_DEADLINE`], one not handed is the queue's at once, and a
//! withdraw the provider answers past the deadline is settled on the chain when it comes.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures::future::join_all;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::run::queue::{QueueItemDeliveryFailureCause, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::run_control::{
    WithdrawQueuedMessageParams, WithdrawQueuedMessageResult,
};
use sidekicks_session::driver_resolution::read_run_driver;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, RecordedQueueItemState};
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use crate::delivery::chain::ChainJob;
use crate::delivery::run_end::failed_delivery;
use crate::delivery::state::{HandReply, HandRoute};
use crate::delivery::{DeliveryError, QueueDelivery, QueueWithdrawal, WITHDRAW_DEADLINE};
use crate::read;
use crate::refusals::UnreturnedReason;

/// The answer a withdraw job sends its caller: each candidate's withdrawal, or the failure that
/// stopped them.
pub(super) type WithdrawReply = Result<HashMap<QueueItemId, QueueWithdrawal>, DeliveryError>;

/// A take-back's withdraws, run when the chain reaches them unless their deadline passed first.
pub(super) struct WithdrawJob {
    /// The handed messages to take back.
    candidates: Vec<(QueueItemRecord, u64)>,
    /// Canceled once the caller stops waiting.
    deadline: CancellationToken,
    /// Set when the withdraws start, under its lock, which the caller reads as it cancels. A plain
    /// boolean no holder leaves half-written, so a poisoned lock still holds a whole flag.
    has_started: Arc<Mutex<bool>>,
    /// Where the withdrawals go; dropped unsent when the deadline passed first.
    reply: oneshot::Sender<WithdrawReply>,
}

/// A withdraw answered after the deadline, for the hand it was asked of.
pub(super) struct LateWithdraw {
    /// The message.
    pub(super) item: QueueItemRecord,
    /// The run it was handed for.
    handed_run_id: RunId,
    /// The hand the withdraw was asked of.
    hand_number: u64,
    /// The dispatch that was still outstanding at the deadline.
    provider_id: Option<QueueItemId>,
    /// The provider's answer, absent on a transport failure.
    answer: Option<WithdrawQueuedMessageResult>,
}

impl QueueDelivery {
    /// Takes `items` back from their provider ahead of a change to them and says of each whether
    /// it is the queue's to change: waiting, unreserved, and not handed or
    /// given back. One a resume read is taken at once, the resume going to its provider off the
    /// session lock; any other handed one is withdrawn on the session's chain within
    /// [`WITHDRAW_DEADLINE`], and one the provider did not give back in time, or that the chain did
    /// not reach by then, reads not delivered. Called under `hold`; fails when a read or a write
    /// fails. Only the interrupted selection's own reattachment can reclaim it.
    pub(crate) async fn take_back(
        &self,
        hold: &KeyHold<'_, SessionId>,
        items: &[QueueItemRecord],
        selection: Option<InterventionId>,
    ) -> Result<HashMap<QueueItemId, QueueWithdrawal>, DeliveryError> {
        let candidates: Vec<_> = items
            .iter()
            .filter(|item| {
                item.session_id == *hold.key()
                    && item.state == RecordedQueueItemState::Queued
                    && !self.is_opening(item)
                    && !self.has_send_now_hold(item, selection)
            })
            .collect();
        // Under the session lock no hand of an unhanded message joins the chain, so one not
        // handed now stays with the queue and needs no withdraw.
        let mut handed = Vec::new();
        let mut withdrawals: HashMap<QueueItemId, QueueWithdrawal> = HashMap::new();
        {
            let state = self.lock_state();
            for item in candidates {
                let withdrawal = match state.hand_of(&item.id) {
                    None => QueueWithdrawal::Returned,
                    Some(hand)
                        if hand.session_id == item.session_id
                            && hand.receipt.is_none()
                            && matches!(hand.route, HandRoute::Driver(_)) =>
                    {
                        handed.push((item.clone(), hand.hand_number));
                        continue;
                    }
                    Some(_) => QueueWithdrawal::Unreturned(UnreturnedReason::Taken),
                };
                withdrawals.insert(item.id, withdrawal);
            }
        }
        if !handed.is_empty() {
            withdrawals.extend(self.withdraw_on_chain(*hold.key(), handed).await?);
        }
        let returned: Vec<QueueItemId> = withdrawals
            .iter()
            .filter(|(_, withdrawal)| **withdrawal == QueueWithdrawal::Returned)
            .map(|(item_id, _)| *item_id)
            .collect();
        let still_waiting = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let items = QueueItemReader::new(reader);
                let mut still_waiting = HashSet::new();
                for item_id in returned {
                    if items
                        .get(&item_id)?
                        .is_some_and(|item| item.state == RecordedQueueItemState::Queued)
                    {
                        still_waiting.insert(item_id);
                    }
                }
                Ok::<_, DeliveryError>(still_waiting)
            })
            .await?;
        Ok(items
            .iter()
            .map(|item| {
                let withdrawal = match withdrawals.get(&item.id) {
                    Some(QueueWithdrawal::Returned) if still_waiting.contains(&item.id) => {
                        QueueWithdrawal::Returned
                    }
                    Some(QueueWithdrawal::Unreturned(reason)) => {
                        QueueWithdrawal::Unreturned(*reason)
                    }
                    Some(QueueWithdrawal::Returned) | None => {
                        QueueWithdrawal::Unreturned(UnreturnedReason::Taken)
                    }
                };
                (item.id, withdrawal)
            })
            .collect())
    }

    // Withdraws the handed `candidates` on the session's chain within the deadline; each the chain
    // did not reach in time reads not delivered.
    async fn withdraw_on_chain(
        &self,
        session_id: SessionId,
        mut candidates: Vec<(QueueItemRecord, u64)>,
    ) -> Result<HashMap<QueueItemId, QueueWithdrawal>, DeliveryError> {
        let deadline = CancellationToken::new();
        let has_started = Arc::new(Mutex::new(false));
        let (reply_sender, mut reply) = oneshot::channel();
        let job = WithdrawJob {
            candidates: candidates.clone(),
            deadline: deadline.clone(),
            has_started: Arc::clone(&has_started),
            reply: reply_sender,
        };
        self.push(session_id, ChainJob::Withdraw(job));
        // A job the chain dropped unanswered was not reached either.
        let answered = if let Some(answered) =
            wait_within(Pin::new(&mut reply), WITHDRAW_DEADLINE, None).await
        {
            answered.ok()
        } else {
            let is_started = {
                let is_started = lock(&has_started);
                deadline.cancel();
                *is_started
            };
            // Started withdraws are bounded by the same deadline, so they answer at once.
            if is_started { reply.await.ok() } else { None }
        };
        if let Some(answer) = answered {
            return answer;
        }
        // Invalidate every unissued steer together, before awaiting the first
        // write. An already-issued hand stays available for a late receipt.
        let mut answer = HashMap::new();
        {
            let mut state = self.lock_state();
            candidates.retain(|(item, number)| {
                if state
                    .hand_of(&item.id)
                    .is_some_and(|hand| hand.hand_number != *number || hand.receipt.is_some())
                {
                    let taken = QueueWithdrawal::Unreturned(UnreturnedReason::Taken);
                    answer.insert(item.id, taken);
                    return false;
                }
                state.drop_unsent(item.id, *number);
                true
            });
        }
        for (item, _) in &candidates {
            self.record_unreturned(item, "waited past the deadline behind earlier hands")
                .await?;
            let reason = UnreturnedReason::NotDelivered;
            answer.insert(item.id, QueueWithdrawal::Unreturned(reason));
        }
        Ok(answer)
    }

    /// Withdraws every candidate at once, unless the caller's deadline passed before the chain
    /// reached the job: the caller has then answered for them, and nothing reaches the driver.
    pub(super) async fn withdraw_all(&self, session_id: SessionId, job: WithdrawJob) {
        let WithdrawJob {
            candidates,
            deadline,
            has_started,
            reply,
        } = job;
        {
            let mut is_started = lock(&has_started);
            if deadline.is_cancelled() {
                return;
            }
            *is_started = true;
        }
        let withdrawals = join_all(
            candidates
                .iter()
                .map(|(item, number)| self.withdraw(session_id, item, *number, &deadline)),
        )
        .await;
        let answer: WithdrawReply = candidates
            .iter()
            .zip(withdrawals)
            .map(|((item, _), withdrawal)| withdrawal.map(|withdrawal| (item.id, withdrawal)))
            .collect();
        // A caller that left reads no failure, so the log keeps it.
        if let Err(Err(error)) = reply.send(answer) {
            tracing::error!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "taking queued messages back from their provider failed"
            );
        }
    }

    // One withdraw of a take-back, bounded by the take-back's deadline. A message the provider
    // does not answer for in time stays handed, since the provider may still start a turn with
    // it, and its late answer is settled on the chain.
    async fn withdraw(
        &self,
        session_id: SessionId,
        item: &QueueItemRecord,
        number: u64,
        deadline: &CancellationToken,
    ) -> Result<QueueWithdrawal, DeliveryError> {
        let handed = self.lock_state().hand_of(&item.id).cloned();
        let Some(handed) = handed else {
            return Ok(QueueWithdrawal::Returned);
        };
        let can_withdraw = match handed.route {
            HandRoute::Driver(handing) => handing.can_withdraw,
            HandRoute::Continue { .. } => false,
        };
        if handed.hand_number != number
            || handed.session_id != session_id
            || !can_withdraw
            || handed.receipt.is_some()
        {
            return Ok(QueueWithdrawal::Unreturned(UnreturnedReason::Taken));
        }
        let driver = read_run_driver::<DeliveryError>(
            &self.shared.deps.pool,
            &self.shared.deps.providers,
            handed.run_id,
        )
        .await?;
        let params = WithdrawQueuedMessageParams {
            session_id,
            run_id: handed.run_id,
            client_idempotency_key: item.id,
        };
        let mut withdrawing = Box::pin(async move { driver.withdraw_queued_message(params).await });
        match wait_within(withdrawing.as_mut(), WITHDRAW_DEADLINE, Some(deadline)).await {
            None => {
                let delivery = self.clone();
                let late_item = item.clone();
                self.shared.tasks.spawn(
                    async move {
                        // An already available answer wins a race with stop.
                        // A process that never replies cannot hold shutdown.
                        let answered = tokio::select! {
                            biased;
                            result = withdrawing => result,
                            () = delivery.shared.stopping.cancelled() => return,
                        };
                        let answer = match answered {
                            Ok(answer) => {
                                tracing::info!(
                                    session_id = %session_id,
                                    queue_item_id = %late_item.id,
                                    answer = ?answer,
                                    "the provider answered a withdraw after the deadline"
                                );
                                Some(answer)
                            }
                            Err(error) => {
                                tracing::warn!(
                                    session_id = %session_id,
                                    queue_item_id = %late_item.id,
                                    error = &error as &(dyn Error + 'static),
                                    "a withdraw failed after the deadline"
                                );
                                None
                            }
                        };
                        let late = LateWithdraw {
                            item: late_item,
                            handed_run_id: handed.run_id,
                            hand_number: handed.hand_number,
                            provider_id: handed.provider_id,
                            answer,
                        };
                        delivery.push(session_id, ChainJob::LateWithdraw(Box::new(late)));
                    }
                    .instrument(tracing::Span::current()),
                );
                self.record_withdraw_failure(
                    item,
                    handed.run_id,
                    "was not answered within the deadline",
                )
                .await?;
                Ok(QueueWithdrawal::Unreturned(UnreturnedReason::NotDelivered))
            }
            Some(Err(error)) => {
                tracing::warn!(
                    session_id = %session_id,
                    queue_item_id = %item.id,
                    error = &error as &(dyn Error + 'static),
                    "a withdraw of a queued message failed"
                );
                self.record_withdraw_failure(item, handed.run_id, "failed")
                    .await?;
                self.forget_hand(item.id);
                Ok(QueueWithdrawal::Unreturned(UnreturnedReason::NotDelivered))
            }
            // A hook can claim the message during the driver lookup.
            Some(Ok(WithdrawQueuedMessageResult::AwaitingReceipt {})) => {
                Ok(QueueWithdrawal::Unreturned(UnreturnedReason::Taken))
            }
            Some(Ok(WithdrawQueuedMessageResult::AlreadyDelivered {})) => {
                let reply = HandReply::Taken(handed.run_id);
                self.settle_reply(
                    session_id,
                    item.id,
                    reply,
                    Some(handed.hand_number),
                    handed.provider_id,
                )
                .await?;
                Ok(QueueWithdrawal::Unreturned(UnreturnedReason::Taken))
            }
            Some(Ok(WithdrawQueuedMessageResult::Withdrawn {})) => {
                self.forget_hand(item.id);
                Ok(QueueWithdrawal::Returned)
            }
        }
    }

    /// Settles a withdraw answered past the deadline, unless the message's hand changed since the
    /// withdraw saw it: one the provider had taken is admitted late, and with the message no
    /// longer the provider's to keep, its interrupted run is continued. Fails when a read or the
    /// admission's write fails.
    pub(super) async fn settle_late_withdraw(
        &self,
        session_id: SessionId,
        late: LateWithdraw,
    ) -> Result<(), DeliveryError> {
        let reply = match late.answer {
            Some(WithdrawQueuedMessageResult::AlreadyDelivered {}) => {
                HandReply::Taken(late.handed_run_id)
            }
            Some(WithdrawQueuedMessageResult::Withdrawn {}) => HandReply::GivenBack,
            Some(WithdrawQueuedMessageResult::AwaitingReceipt {}) => return Ok(()),
            None => {
                let mut state = self.lock_state();
                let Some(hand) = state.hand_of(&late.item.id) else {
                    return Ok(());
                };
                if hand.session_id == session_id
                    && hand.hand_number == late.hand_number
                    && hand.receipt.is_none()
                {
                    state.forget_hand(&late.item.id);
                    drop(state);
                    self.shared
                        .deps
                        .continuation
                        .continue_interrupted_run(session_id, late.handed_run_id);
                }
                return Ok(());
            }
        };
        self.settle_reply(
            session_id,
            late.item.id,
            reply,
            Some(late.hand_number),
            late.provider_id,
        )
        .await
    }

    // A failed write cannot turn an uncertain hand into a queued, retryable message.
    async fn record_withdraw_failure(
        &self,
        item: &QueueItemRecord,
        run_id: RunId,
        what: &str,
    ) -> Result<(), DeliveryError> {
        self.record_unreturned(item, what).await.inspect_err(|_| {
            self.lock_state()
                .keep_unanswered(item.id, item.sent_now_id.is_some());
            self.shared
                .deps
                .continuation
                .continue_interrupted_run(item.session_id, run_id);
        })
    }

    // A handed message its provider did not give back: whether it reaches the agent is unknown, so
    // while it still waits it reads not delivered and can be sent again.
    async fn record_unreturned(
        &self,
        item: &QueueItemRecord,
        what: &str,
    ) -> Result<(), DeliveryError> {
        tracing::warn!(
            session_id = %item.session_id,
            queue_item_id = %item.id,
            "the withdraw of a queued message {what}"
        );
        let is_waiting = read::item::<DeliveryError>(&self.shared.deps.pool, item.id)
            .await?
            .is_some_and(|current| current.state == RecordedQueueItemState::Queued);
        if is_waiting {
            let failed = failed_delivery(QueueItemDeliveryFailureCause::NotReturned, None);
            self.record_failed(item, failed).await?;
        }
        Ok(())
    }
}
