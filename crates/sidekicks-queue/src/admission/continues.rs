//! The continue of an interrupted run: its place at the gate again, its opening taken under the
//! session's lock, and what a continue that failed leaves for the run's messages. A compaction
//! first among the run's waiting items runs before the continue. A review, a plan message or a
//! compaction is never a continue's opening: one left waiting for the run with no message beside
//! it goes on to a next run of its own. A continue that finds a newer lead run, a turn its provider
//! started, holding the session's turn gives way to that run: the run stays interrupted and its
//! messages, marked nothing, go to that run, which takes them over as it runs. A continue whose run
//! the cut of an earlier turn too long for the context window rolled back whole does not go on:
//! what is left waiting for it opens a next run of its own.

use std::borrow::Borrow;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemNotDeliveredReason, read_message_words,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, QueueMessageBody};
use sidekicks_session::run::read::{RunStateReader, read_turn_taken_through};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::start_request::{AfterDelivery, DaemonStopRefusal, RunContinueRequest};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::compactions::CompactionsRun;
use super::next_lead_run::NextLeadRun;
use super::opening::DriverOpening;
use super::{
    Placed, QueueAdmission, is_invalid_transition, is_turn_taken_refusal, is_waiting, log_failure,
};
use crate::delivery::run_end::failed_delivery_reason;
use crate::error::QueueError;
use crate::read;

impl QueueAdmission {
    /// An ordinary interruption can continue with any waiting words. An interruption at a
    /// limit needs a message carrying the person's grant for this exact run version.
    /// Recheck under the queue hold before claiming work after a gate, wait or compaction.
    pub(crate) async fn continue_version(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Option<i64>, QueueError> {
        let decision = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let Some(run) = RunStateReader::new(reader).read_run(&run_id)? else {
                    return Ok::<_, QueueError>(None);
                };
                if run.session_id != session_id || run.state != RunState::Interrupted {
                    return Ok(None);
                }
                let requested = QueueItemReader::new(reader).requests_continue(run_id)?;
                Ok(Some((run.version, requested)))
            })
            .await?;
        let Some((version, requested)) = decision else {
            return Ok(None);
        };
        if !requested && self.interrupt_trigger(session_id, run_id).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(version))
    }

    pub(super) async fn continue_interrupted(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        version: i64,
    ) -> Result<(), QueueError> {
        let mut spend = self.watch_spend(session_id);
        if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
            return Ok(());
        }
        let mut pending = self.pending_reservation(run_id);
        let (provider, provider_account_id, driver) =
            self.admit_session_account(session_id).await?;
        if !self
            .admit_continue(
                &provider,
                provider_account_id,
                driver.as_ref(),
                session_id,
                run_id,
                version,
            )
            .await?
        {
            return Ok(());
        }
        if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
            self.release(run_id);
            return Ok(());
        }
        if self
            .deps
            .refused_turn_cuts
            .cut_refused_turn(session_id, Some(run_id))
            .await
        {
            // The cut of an earlier turn too long for the context window rolled the run back whole
            // and handed back what it took, so it does not go on: the messages left waiting for it
            // open the session's next lead run instead; the run's reservation goes with `pending`.
            self.release(run_id);
            return self.queue_rolled_back_run_waiting(session_id, run_id).await;
        }
        if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
            self.release(run_id);
            return Ok(());
        }
        let execution_posture = self
            .deps
            .provider_sessions
            .read_execution_posture(session_id, self.work_payer(session_id).await?, None)
            .await?;
        // A compaction first among the waiting items, `Send now`'s among them, runs before the
        // continue; one refused for now waits, first, until what it waits on changes, and one
        // refused while a newer lead run holds the turn goes to that run.
        let (opening, own_run_id) = loop {
            if let CompactionsRun::Stopped = self
                .run_first_compactions(session_id, run_id, Some(version))
                .await?
            {
                self.release(run_id);
                return Ok(());
            }
            if !self.wait_for_lead(session_id, run_id, &mut spend).await? {
                self.release(run_id);
                return Ok(());
            }
            let hold = self.hold_session_for_opening(session_id, run_id).await?;
            if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
                return Err(RunRefusal::TurnTaken { session_id, run_id }.into());
            }
            if self.continue_version(session_id, run_id).await? != Some(version) {
                self.release(run_id);
                return Ok(());
            }
            // An interrupt or reorder may have put a compaction first while we waited.
            if self.is_held_compaction_first(run_id).await? {
                continue;
            }
            let lead_waiting = self.read_waiting(run_id).await?;
            let mut messages = Vec::new();
            let mut own_run_items = Vec::new();
            for item in lead_waiting
                .into_iter()
                .filter(|item| item.goes_to_lead() && !item.body.is_quota_continuation())
            {
                match item.body.as_message().cloned() {
                    Some(message) => messages.push(LeadMessage { item, message }),
                    None => own_run_items.push(item),
                }
            }
            let head = self.take_opening(pending, &messages);
            if let Some(opening) = &head
                && !self
                    .accepts_opening(
                        run_id,
                        &opening.item,
                        driver.as_ref(),
                        QueueItemDeliveryFailureCause::ContinueFailed,
                    )
                    .await?
            {
                pending = self.pending_reservation(run_id);
                continue;
            }
            let own_run_id = if head.is_none() && !own_run_items.is_empty() {
                match self.queue_next_lead_run(&hold, &own_run_items).await? {
                    NextLeadRun::Queued(own_run_id) => Some(own_run_id),
                    NextLeadRun::Live(_) => None,
                }
            } else {
                None
            };
            break (head, own_run_id);
        };
        let Some(LeadMessage {
            item: opening,
            message,
        }) = opening
        else {
            // Nothing is left to continue the run with, so it rests holding no place.
            self.release(run_id);
            if let Some(own_run_id) = own_run_id {
                self.start(session_id, own_run_id);
            }
            return Ok(());
        };
        let continued = self
            .deps
            .engine
            .continue_run(RunContinueRequest {
                turn: self.turn_start(
                    session_id,
                    run_id,
                    &driver,
                    DriverOpening::of_message(opening.id, &message),
                    execution_posture,
                    None,
                ),
                // None for a message of files alone, whose row already recorded what it carries.
                opening_words: read_message_words(&message.content),
            })
            .await;
        if let Err(continue_error) = continued {
            // A run its provider is continuing is handed the opening with the rest once it runs.
            let (_hold, settled) = self.deps.session_lock.hold_settled(session_id).await;
            self.deps.openings.remove(run_id);
            if DaemonStopRefusal::is_among_causes(&continue_error) {
                self.release(run_id);
                return Ok(());
            }
            settled?;
            // The turn failed after the provider recorded its input. Keep the
            // run's failure and admit only the original, still-targeted opening.
            if std::iter::successors(Some(&continue_error as &(dyn Error + 'static)), |&error| {
                error.source()
            })
            .any(<dyn Error>::is::<AfterDelivery>)
            {
                let admission = async {
                    if let Some(current) =
                        read::item::<QueueError>(&self.deps.pool, opening.id).await?
                        && current.target_run_id == Some(run_id)
                        && is_waiting(&current)
                    {
                        self.record_admitted(&current, run_id).await?;
                    }
                    Ok::<_, QueueError>(())
                }
                .await;
                return Err(match admission {
                    Ok(()) => continue_error.into(),
                    Err(cleanup) => QueueError::Unsettled(Box::new(CleanupFailures::new(
                        continue_error.into(),
                        vec![cleanup],
                        "recording the continued opening",
                    ))),
                });
            }
            let is_interrupted = self.continue_version(session_id, run_id).await? == Some(version);
            let error = QueueError::from(continue_error);
            if is_invalid_transition(&error) || !is_turn_taken_refusal(&error) && !is_interrupted {
                return Err(error);
            }
            let current = read::item::<QueueError>(&self.deps.pool, opening.id).await?;
            // A newer lead run that took the session's turn, or the messages even while the driver
            // held the continue back, takes the opening with them.
            if is_turn_taken_refusal(&error)
                || current
                    .as_ref()
                    .is_some_and(|current| current.target_run_id != Some(run_id))
            {
                return Err(RunRefusal::TurnTaken { session_id, run_id }.into());
            }
            if current.as_ref().is_some_and(is_waiting) {
                self.record_failed_opening(
                    &opening,
                    &error,
                    QueueItemDeliveryFailureCause::ContinueFailed,
                )
                .await?;
            }
            return Err(error);
        }
        self.record_admitted(&opening, run_id).await?;
        self.deps.openings.remove(run_id);
        Ok(())
    }

    // What a continue that failed leaves: a run its provider continues, or one that ended another
    // way, keeps its messages; one a newer lead run took the turn or the messages from hands that
    // run what it took over; any other leaves those still waiting for it not delivered.
    pub(super) async fn settle_failed_continue(
        &self,
        session_id: SessionId,
        run_id: RunId,
        version: i64,
        error: QueueError,
    ) {
        if is_invalid_transition(&error)
            || matches!(
                error,
                QueueError::Stopped | QueueError::SettlementPending(_)
            )
        {
            return;
        }
        if is_turn_taken_refusal(&error) {
            self.release(run_id);
            if let Err(hand) = self.hand_taken_over(session_id, run_id).await {
                log_failure(
                    session_id,
                    run_id,
                    &hand,
                    "handing a continue's messages to the run that took them over failed",
                );
            }
            return;
        }
        let hold = match self.deps.session_lock.hold_checked(session_id).await {
            Ok(hold) => hold,
            Err(error) => {
                log_failure(
                    session_id,
                    run_id,
                    &error,
                    "settling a failed continue was deferred",
                );
                return;
            }
        };
        let is_interrupted = match self.continue_version(session_id, run_id).await {
            Ok(current) => current == Some(version),
            Err(read) => {
                log_failure(
                    session_id,
                    run_id,
                    &read,
                    "reading a run after its failed continue",
                );
                false
            }
        };
        if !is_interrupted {
            return;
        }
        log_failure(
            session_id,
            run_id,
            &error,
            "continuing an interrupted run failed",
        );
        self.release(run_id);
        let marked = self
            .mark_waiting_undelivered(
                &hold,
                run_id,
                failed_delivery_reason(
                    QueueItemDeliveryFailureCause::ContinueFailed,
                    Some(&error as &(dyn Error + 'static)),
                ),
            )
            .await;
        if let Err(mark) = marked {
            log_failure(
                session_id,
                run_id,
                &mark,
                "settling the messages of a run after its failed continue failed",
            );
        }
    }

    // Start a new run for the waiting items of a rolled-back turn. A lead run opened
    // since takes those items instead.
    async fn queue_rolled_back_run_waiting(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let next_run = {
            let hold = self.hold_session_for_opening(session_id, run_id).await?;
            let waiting: Vec<QueueItemRecord> = self
                .read_waiting(run_id)
                .await?
                .into_iter()
                .filter(|item| item.goes_to_lead() && !item.body.is_quota_continuation())
                .collect();
            if waiting.is_empty() {
                None
            } else {
                Some(self.queue_next_lead_run(&hold, &waiting).await?)
            }
        };
        if let Some(NextLeadRun::Queued(next_run_id)) = next_run {
            self.start(session_id, next_run_id);
        }
        Ok(())
    }

    // The session's newest lead run that has not ended.
    pub(super) async fn read_live_lead_run(
        &self,
        session_id: SessionId,
    ) -> Result<Option<RunId>, QueueError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(QueueItemReader::new(reader).read_live_lead_run(&session_id)?)
            })
            .await
    }

    // The lead messages a newer lead run took over from the given-up continue of `run_id` go to
    // that run now that the continue's opening is no longer one; those it has not yet taken over
    // go to it as it runs.
    async fn hand_taken_over(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let hold = self.deps.session_lock.hold_checked(session_id).await?;
        let current_run_id = self.read_live_lead_run(session_id).await?;
        if let Some(current_run_id) = current_run_id.filter(|current| *current != run_id) {
            self.deps
                .delivery
                .hand_waiting(&hold, current_run_id)
                .await?;
        }
        Ok(())
    }

    // Takes the continued run's place at the gate: its parked place again, the run going on while
    // it waits, or a new place it waits for as a start does. Answers `false` when that wait
    // outlived the delivery timeout, its messages then not delivered and its held compactions
    // moved to a run of their own, or the place was released meanwhile.
    async fn admit_continue(
        self: &Arc<Self>,
        provider: &ProviderId,
        provider_account_id: ProviderAccountId,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        run_id: RunId,
        version: i64,
    ) -> Result<bool, QueueError> {
        if self.lock().places.contains_key(&run_id) {
            self.resume(run_id);
            return Ok(true);
        }
        match self
            .take_place(
                provider,
                provider_account_id,
                None,
                driver,
                session_id,
                run_id,
            )
            .await?
        {
            Placed::Admitted => Ok(true),
            Placed::Released => Ok(false),
            Placed::TimedOut => {
                let hold = self.hold_session_for_opening(session_id, run_id).await?;
                if self.continue_version(session_id, run_id).await? != Some(version) {
                    return Ok(false);
                }
                let (compactions, rest) = self.partition_held_compactions(run_id).await?;
                for item in rest.iter().filter(|item| item.goes_to_lead()) {
                    self.record_not_delivered(item, QueueItemNotDeliveredReason::TimedOut {})
                        .await?;
                }
                // The run rests; its held compactions go to a run of their own.
                if !compactions.is_empty()
                    && let NextLeadRun::Queued(own_run_id) =
                        self.queue_next_lead_run(&hold, &compactions).await?
                {
                    self.start(session_id, own_run_id);
                }
                Ok(false)
            }
        }
    }
}

// A message of the lead's waiting for the continued run, its body read once as a message.
#[derive(Clone)]
struct LeadMessage {
    item: QueueItemRecord,
    message: QueueMessageBody,
}

impl Borrow<QueueItemRecord> for LeadMessage {
    fn borrow(&self) -> &QueueItemRecord {
        &self.item
    }
}
