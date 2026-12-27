//! The run queue as an interrupt uses it: the hold on a run's hands while a person's interrupt
//! settles, the run's end with the interrupt's choice for its waiting messages in the same write,
//! the release that applies that choice to a run that ended first, recorded on the interrupt's row
//! when it fails and settled again at the session's next hold, and `Send now`, which hands a
//! waiting message ahead of what its provider holds instead of interrupting, or keeps it first
//! and marked for a run that takes no message now.

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::InterventionId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::run_control::InterruptPendingChoice;
use sidekicks_session::interventions::interrupt_queue::{
    InterruptCause, InterruptChoice, InterruptEnd, InterruptQueue, InterruptQueueError,
    QueuedChildStop, SendNow, SendNowOrder, SendNowOutcome,
};
use sidekicks_session::interventions::store::{
    UnreleasedInterrupt, clear_unreleased_statement, read_unreleased_interrupts,
    record_unreleased_statement,
};
use sidekicks_session::queue_store::{QueueItemRecord, RecordedQueueItemState};
use sidekicks_session::run::read::{RunStateReader, read_run_through};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::RunQueue;
use crate::delivery::{InterruptHoldRelease, QueueWithdrawal, reordered_of};
use crate::error::QueueError;
use crate::read;
use crate::session_lock::UnreleasedInterrupts;

mod send_now;

// What a release left unsettled records once its choice settled, applied or not due: nothing more
// to apply, only what the hold held back to settle.
const CHOICE_SETTLED: InterruptChoice = InterruptChoice::KEEP_WAITING;

// How the settle of a released hold went: whether the interrupt's choice is settled (applied, or
// not due), and the whole settle's outcome.
struct ReleaseSettle {
    is_choice_settled: bool,
    settled: Result<(), QueueError>,
}

impl InterruptQueue for RunQueue {
    fn stop_queued_child(
        &self,
        run_id: RunId,
        cancel: Option<AppendCancellation>,
    ) -> BoxFuture<'_, Result<QueuedChildStop, InterruptQueueError>> {
        async move {
            let session_id = self.session_of_run(run_id).await?;
            let hold = self.session_lock.hold_checked(session_id).await?;
            Ok(self
                .admission
                .stop_queued_child(&hold, run_id, cancel)
                .await?)
        }
        .boxed()
    }

    fn send_now(
        &self,
        send: SendNow,
    ) -> BoxFuture<'_, Result<SendNowOutcome, InterruptQueueError>> {
        async move { Ok(self.send_now_under_hold(send).await?) }.boxed()
    }

    fn send_now_order(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        first_id: QueueItemId,
        version: SafeInt<0>,
    ) -> BoxFuture<'_, Result<SendNowOrder, InterruptQueueError>> {
        async move {
            Ok(self
                .reserve_order(run_id, intervention_id, first_id, version)
                .await?)
        }
        .boxed()
    }

    fn restore_interrupt_hold(
        &self,
        session_id: SessionId,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
        is_accepted: bool,
    ) {
        self.delivery.restore_interrupt_hold(
            session_id,
            run_id,
            intervention_id,
            choice,
            is_accepted,
        );
    }

    fn hold_for_interrupt(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
        cancel: Option<AppendCancellation>,
    ) -> BoxFuture<'_, Result<bool, InterruptQueueError>> {
        async move {
            let session_id = self.session_of_run(run_id).await?;
            let hold = self.session_lock.hold_checked(session_id).await?;
            if cancel.as_ref().is_some_and(AppendCancellation::is_canceled) {
                return Ok(false);
            }
            if choice.deliver_first.is_some()
                && self.delivery.has_other_choice(run_id, intervention_id)
            {
                // The validation under this same lock will refuse an absent hold.
                return Ok(true);
            }
            self.delivery
                .hold_for_interrupt(&hold, run_id, intervention_id, choice)
                .await;
            Ok(true)
        }
        .boxed()
    }

    fn end_run_for_interrupt(
        &self,
        end: InterruptEnd,
    ) -> BoxFuture<'_, Result<bool, InterruptQueueError>> {
        async move { Ok(self.end_run_under_hold(end).await?) }.boxed()
    }

    fn release_interrupt(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> BoxFuture<'_, Result<(), InterruptQueueError>> {
        async move {
            let Some(session_id) = self.delivery.interrupt_session(run_id, intervention_id) else {
                return Ok(());
            };
            Ok(self
                .release_under_hold(session_id, run_id, intervention_id, choice)
                .await?)
        }
        .boxed()
    }

    fn release_interrupt_at_run_end(
        &self,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> BoxFuture<'_, Result<(), InterruptQueueError>> {
        async move {
            let session_id = match self.delivery.interrupt_session(run_id, intervention_id) {
                Some(session_id) => session_id,
                None if choice == CHOICE_SETTLED => return Ok(()),
                None => self.session_of_run(run_id).await?,
            };
            // A run's end written under the session's hold lets its settled interrupts go from
            // inside that hold, so the release waits for the hold on a task of its own.
            let queue = self.this.clone();
            self.releases.spawn(async move {
                let Some(queue) = queue.upgrade() else {
                    return;
                };
                if let Err(error) = queue
                    .release_under_hold(session_id, run_id, intervention_id, choice)
                    .await
                {
                    tracing::error!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "settling what an interrupt's released hold held back failed; the \
                         session's next hold settles it again"
                    );
                }
            });
            Ok(())
        }
        .boxed()
    }
}

impl UnreleasedInterrupts for RunQueue {
    fn settle_unreleased<'call>(
        &'call self,
        hold: &'call KeyHold<'_, SessionId>,
    ) -> BoxFuture<'call, Result<(), QueueError>> {
        async move {
            let session_id = *hold.key();
            self.lifecycle.retry_kept(session_id);
            self.delivery.retry_late(session_id).await;
            let mut unreleased = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>(read_unreleased_interrupts(reader, &session_id)?)
                })
                .await?;
            self.delivery.include_deferred(session_id, &mut unreleased);
            let mut first_failure = None;
            let mut note_failure = |run_id: RunId, error: QueueError| {
                if first_failure.is_some() {
                    tracing::error!(
                        session_id = %session_id,
                        run_id = %run_id,
                        error = &error as &(dyn std::error::Error + 'static),
                        "settling again what an interrupt's release left unsettled failed"
                    );
                } else {
                    first_failure = Some(error);
                }
            };
            for interrupt in unreleased {
                if let Err(error) = self.settle_unreleased_interrupt(hold, interrupt).await {
                    note_failure(interrupt.run_id, error);
                }
            }
            // A run's end held back for an interrupt whose release found no row to record its
            // failed settle on.
            for run_id in self.lifecycle.ends_no_longer_held(hold) {
                if let Err(error) = self
                    .lifecycle
                    .settle_end_after_interrupt(hold, run_id)
                    .await
                {
                    note_failure(run_id, error);
                }
            }
            if let Some(error) = first_failure {
                return Err(error);
            }
            for run_id in self.delivery.deferred_resumes(session_id) {
                self.retry_deferred_resume(run_id);
            }
            // A limit release is a new send. A fault admitting it must not
            // prevent the person from changing or sending their own words.
            if let Err(error) = self.settle_limit_releases(hold).await {
                tracing::warn!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a limit release is waiting for the next queue settlement"
                );
            }
            Ok(())
        }
        .boxed()
    }
}

impl RunQueue {
    // Under the session's hold and on the hand chain, so no hand, withdraw or replay moves a
    // message under the write: the run's end with the interrupt's writes for its messages. Once
    // written, the hold of every interrupt the end settled goes.
    async fn end_run_under_hold(&self, end: InterruptEnd) -> Result<bool, QueueError> {
        let InterruptEnd {
            run_id,
            accepted_run_version,
            cause,
            canceled,
            verdict,
        } = end;
        let session_id = self.session_of_run(run_id).await?;
        let hold = self.session_lock.hold_session(session_id).await;
        let (pending, deliver_first, limit, cut_turn) = match cause {
            InterruptCause::Person(choice) => (choice.pending, choice.deliver_first, None, None),
            InterruptCause::Limit { limit, cut_turn } => (
                InterruptPendingChoice::KeepWaiting,
                None,
                Some(limit),
                cut_turn,
            ),
            InterruptCause::Undo => (InterruptPendingChoice::KeepWaiting, None, None, None),
        };
        let settled = verdict.settled_interventions.clone();
        let (is_ended, waits_for_receipt) = self
            .delivery
            .run_between_hands(session_id, async {
                let writes = self
                    .delivery
                    .interrupt_end_writes(run_id, pending, deliver_first, &canceled)
                    .await?;
                let mut companions = verdict;
                // An unanswered steer may still occupy the first place. Persist
                // the whole choice with this end until the provider settles it.
                if let Some(choice) = writes.deferred {
                    companions.statements.extend(
                        settled
                            .iter()
                            .map(|id| record_unreleased_statement(id, choice)),
                    );
                } else {
                    companions.statements.extend(writes.statements);
                    companions.preceding_events.extend(writes.preceding_events);
                }
                let is_ended = self
                    .engine
                    .end_run_for_interrupt(
                        run_id,
                        accepted_run_version,
                        limit,
                        cut_turn,
                        companions,
                    )
                    .await?;
                if is_ended && !writes.changed.is_empty() {
                    if pending == InterruptPendingChoice::ReturnToDraft {
                        // No provider takes these messages from the run that ended.
                        let item_ids: Vec<_> = writes.changed.iter().map(|item| item.id).collect();
                        self.delivery.forget(&item_ids);
                    }
                    self.recorder
                        .raise_committed(&writes.changed, writes.moves_order);
                }
                Ok::<_, QueueError>((is_ended, writes.deferred.is_some()))
            })
            .await?;
        if is_ended && !waits_for_receipt {
            let mut is_released = false;
            for intervention_id in settled {
                is_released |= self
                    .delivery
                    .release_interrupt_hold(run_id, intervention_id)
                    == InterruptHoldRelease::Released;
            }
            if is_released {
                self.settle_released(&hold, run_id).await?;
            }
        }
        Ok(is_ended)
    }

    // Lets go the hold `intervention_id` took on `run_id` under the session's hold; the run's last
    // hold going settles what the hold held back. A failed choice keeps its reservation
    // and is recorded on the interrupt's row, with `keepWaiting` once it has been applied.
    async fn release_under_hold(
        &self,
        session_id: SessionId,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> Result<(), QueueError> {
        let (hold, retried) = self.session_lock.hold_settled(session_id).await;
        let Some(choice) = self
            .delivery
            .release_choice(run_id, intervention_id, choice)
        else {
            // The applied verdict and its choice are already durable. A later
            // receipt finishes the work without asking for another interrupt.
            if matches!(&retried, Err(QueueError::SettlementPending(id)) if *id == run_id) {
                return Ok(());
            }
            return retried;
        };
        let ReleaseSettle {
            is_choice_settled,
            settled,
        } = self
            .settle_release(&hold, run_id, intervention_id, choice)
            .await;
        let left = if is_choice_settled {
            CHOICE_SETTLED
        } else {
            choice
        };
        if settled.is_err()
            && let Err(error) = self
                .writer
                .write(vec![record_unreleased_statement(&intervention_id, left)])
                .await
        {
            tracing::error!(
                session_id = %session_id,
                run_id = %run_id,
                error = &error as &(dyn std::error::Error + 'static),
                "recording an interrupt's unsettled release failed; the session's next hold \
                 retries the remaining work"
            );
        }
        settled.and(retried)
    }

    // Keep hands off the run until the chosen order or draft return is durable. Only the
    // last release lets the run end settle or the live run's queue move again.
    async fn settle_release(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        intervention_id: InterventionId,
        choice: InterruptChoice,
    ) -> ReleaseSettle {
        if choice != CHOICE_SETTLED {
            if self
                .delivery
                .interrupt_session(run_id, intervention_id)
                .is_none()
            {
                // Reconstruct a recorded release after restart.
                self.delivery
                    .hold_for_interrupt(hold, run_id, intervention_id, choice)
                    .await;
            }
            if let Err(error) = self.apply_choice_if_ended(hold, run_id, choice).await {
                self.delivery.defer_release(UnreleasedInterrupt {
                    intervention_id,
                    run_id,
                    choice,
                });
                return ReleaseSettle {
                    is_choice_settled: false,
                    settled: Err(error),
                };
            }
        }
        let released = match self
            .delivery
            .release_interrupt_hold(run_id, intervention_id)
        {
            InterruptHoldRelease::StillHeld => Ok(()),
            InterruptHoldRelease::Released | InterruptHoldRelease::NotHeld => {
                self.settle_released(hold, run_id).await
            }
        };
        ReleaseSettle {
            is_choice_settled: true,
            settled: released,
        }
    }

    // A confirmed return follows just the messages the run moved to its successor.
    // Send now is restricted to the named run and the selected item's queue.
    async fn apply_choice_if_ended(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        choice: InterruptChoice,
    ) -> Result<(), QueueError> {
        let run = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(RunStateReader::new(reader).read_run_parentage(&run_id)?)
            })
            .await?;
        let Some(run) = run.filter(|run| run.state.is_terminal()) else {
            return Ok(());
        };
        if choice.changes_queue() && self.delivery.has_pending_receipt(run_id) {
            return Err(QueueError::SettlementPending(run_id));
        }
        if choice.pending == InterruptPendingChoice::ReturnToDraft
            && let Some((next_run, moved)) = self.lifecycle.moved_leftovers(run_id)
        {
            let mut leftovers = Vec::with_capacity(moved.len());
            for id in moved {
                if let Some(item) = read::item::<QueueError>(&self.pool, id).await?
                    && item.session_id == *hold.key()
                    && item.target_run_id == Some(next_run)
                    && item.state == RecordedQueueItemState::Queued
                {
                    leftovers.push(item);
                }
            }
            if !leftovers.is_empty() {
                self.apply_choice_to_waiting(hold, choice, leftovers)
                    .await?;
            }
            self.lifecycle.forget_moved_leftovers(run_id);
        }
        let mut waiting = read::public_waiting::<QueueError>(&self.pool, run_id).await?;
        if let Some(first) = choice.deliver_first {
            waiting =
                self.delivery
                    .send_now_waiting(run_id, run.parent_run_id.is_some(), first, waiting);
        }
        self.apply_choice_to_waiting(hold, choice, waiting).await
    }

    // Applies an interrupt's choice to `waiting`, messages that waited for its run when the
    // run ended before the interrupt could end it: a return to the draft returns each as the Stop
    // does. One that leaves a queued run they were moved on to with no message to start with ends
    // that run `stopped`, as a removal of its last one does.
    pub(super) async fn apply_choice_to_waiting(
        &self,
        hold: &KeyHold<'_, SessionId>,
        choice: InterruptChoice,
        waiting: Vec<QueueItemRecord>,
    ) -> Result<(), QueueError> {
        match choice.pending {
            InterruptPendingChoice::NextTurn => {
                // What the provider holds goes first in the turn it starts with it.
                let movable: Vec<QueueItemRecord> = waiting
                    .into_iter()
                    .filter(|item| !self.delivery.is_handed(&item.id))
                    .collect();
                if let Some(ordered) = reordered_of(&movable, choice.deliver_first)
                    && ordered.first().map(|item| item.id) != movable.first().map(|item| item.id)
                {
                    self.recorder
                        .record_order(&ordered, &WireInstant::now())
                        .await?;
                }
                Ok(())
            }
            InterruptPendingChoice::ReturnToDraft => {
                let withdrawals = self.delivery.take_back(hold, &waiting, None).await?;
                let returned: Vec<QueueItemRecord> = waiting
                    .into_iter()
                    .filter(|item| withdrawals.get(&item.id) == Some(&QueueWithdrawal::Returned))
                    .collect();
                let Some(first) = returned.first() else {
                    return Ok(());
                };
                let item_ids: Vec<QueueItemId> = returned.iter().map(|item| item.id).collect();
                if let Some(run_id) = first.target_run_id
                    && self.is_queued_run_emptied_by(run_id, &item_ids).await?
                {
                    self.admission
                        .return_emptied_run(hold, run_id, &returned)
                        .await?;
                } else {
                    self.recorder.return_to_draft(&returned).await?;
                }
                self.delivery.forget(&item_ids);
                Ok(())
            }
            // The daemon's own, at a limit and for an undo, holds no queue.
            InterruptPendingChoice::KeepWaiting => Ok(()),
        }
    }

    // What an interrupt's hold held back once it went: an end of the run seen meanwhile, else the
    // messages a live run is handed.
    async fn settle_released(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        self.lifecycle
            .settle_end_after_interrupt(hold, run_id)
            .await?;
        if self.retry_deferred_resume(run_id) {
            return Ok(());
        }
        self.delivery.hand_waiting(hold, run_id).await?;
        self.lifecycle.continue_interrupted_run(hold, run_id).await
    }

    // The resumed turn acquires this same session lock before reading its messages.
    fn retry_deferred_resume(&self, run_id: RunId) -> bool {
        let Some(version) = self.delivery.take_deferred_resume(run_id) else {
            return false;
        };
        let reserved = self.admission.reserved_opening(run_id);
        let queue = self.this.clone();
        self.releases.spawn(async move {
            if let Some(queue) = queue.upgrade() {
                queue.resume_paused_run(run_id, version, reserved).await;
            }
        });
        true
    }

    // Settles one release recorded unsettled, under `hold`, and clears its record; one that fails
    // again after its choice settled is recorded as `keepWaiting`, so the next applies it no second
    // time.
    async fn settle_unreleased_interrupt(
        &self,
        hold: &KeyHold<'_, SessionId>,
        unreleased: UnreleasedInterrupt,
    ) -> Result<(), QueueError> {
        let UnreleasedInterrupt {
            intervention_id,
            run_id,
            choice,
        } = unreleased;
        let ReleaseSettle {
            is_choice_settled,
            settled,
        } = self
            .settle_release(hold, run_id, intervention_id, choice)
            .await;
        if let Err(error) = settled {
            if is_choice_settled
                && choice != CHOICE_SETTLED
                && let Err(rewrite_error) = self
                    .writer
                    .write(vec![record_unreleased_statement(
                        &intervention_id,
                        CHOICE_SETTLED,
                    )])
                    .await
            {
                tracing::error!(
                    session_id = %hold.key(),
                    run_id = %run_id,
                    error = &rewrite_error as &(dyn std::error::Error + 'static),
                    "recording an interrupt's choice as applied failed; its next settle applies it \
                     again"
                );
            }
            return Err(error);
        }
        self.writer
            .write(vec![clear_unreleased_statement(&intervention_id)])
            .await?;
        Ok(())
    }

    async fn session_of_run(&self, run_id: RunId) -> Result<SessionId, QueueError> {
        read_run_through::<QueueError>(&self.pool, run_id)
            .await?
            .map(|run| run.session_id)
            .ok_or_else(|| RunRefusal::NotFound { run_id }.into())
    }
}
