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
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, QueueMessageBody};
use sidekicks_session::run::agent::read_lead_agent_through;
use sidekicks_session::run::read::{read_run_through, read_turn_taken_through};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::start_request::RunContinueRequest;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::compactions::CompactionsRun;
use super::opening::DriverOpening;
use super::{
    Placed, QueueAdmission, is_invalid_transition, is_turn_taken_refusal, is_waiting, log_failure,
};
use crate::delivery::run_end::failed_delivery_reason;
use crate::error::QueueError;
use crate::recorder::{RetargetRun, lead_run_queued};

impl QueueAdmission {
    pub(super) async fn continue_interrupted(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let pending = self.pending_reservation(run_id);
        let (provider, provider_account_id, driver) =
            self.read_run_driver(session_id, run_id).await?;
        if !self
            .admit_continue(
                &provider,
                provider_account_id.clone(),
                driver.as_ref(),
                session_id,
                run_id,
            )
            .await?
        {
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
            return self
                .queue_rolled_back_run_waiting(session_id, run_id, provider_account_id)
                .await;
        }
        let execution_posture = self
            .deps
            .provider_sessions
            .read_execution_posture(session_id, provider_account_id.clone())
            .await?;
        // A compaction first among the waiting items, `Send now`'s among them, runs before the
        // continue; one refused for now waits, first, until what it waits on changes, and one
        // refused while a newer lead run holds the turn goes to that run.
        if let CompactionsRun::Stopped = self.run_first_compactions(session_id, run_id).await? {
            // The run rests as it was for the daemon's next start.
            return Ok(());
        }
        if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
            return Err(RunRefusal::TurnTaken { session_id, run_id }.into());
        }
        // Taken under the lock, so a removal either lands first or finds the opening taken.
        let (opening, own_run_id) = {
            let hold = self.hold_session_for_opening(session_id).await;
            let is_interrupted = read_run_through::<QueueError>(&self.deps.pool, run_id)
                .await?
                .is_some_and(|run| run.state == RunState::Interrupted);
            let lead_waiting: Vec<QueueItemRecord> = if is_interrupted {
                self.read_waiting(run_id)
                    .await?
                    .into_iter()
                    .filter(|item| item.child_handle.is_none())
                    .collect()
            } else {
                Vec::new()
            };
            let mut messages = Vec::new();
            let mut own_run_items = Vec::new();
            for item in lead_waiting {
                match item.body.as_message().cloned() {
                    Some(message) => messages.push(LeadMessage { item, message }),
                    None => own_run_items.push(item),
                }
            }
            let head = self.take_opening(pending, &messages);
            let own_run_id = if head.is_none() && !own_run_items.is_empty() {
                self.queue_own_run_items(&hold, &own_run_items, provider_account_id)
                    .await?
            } else {
                None
            };
            (head, own_run_id)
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
                    true,
                ),
                // None for a message of files alone, whose row already recorded what it carries.
                opening_words: read_message_words(&message.content),
            })
            .await;
        if let Err(continue_error) = continued {
            // A run its provider is continuing is handed the opening with the rest once it runs.
            self.deps.openings.remove(run_id);
            let is_interrupted = read_run_through::<QueueError>(&self.deps.pool, run_id)
                .await?
                .is_some_and(|run| run.state == RunState::Interrupted);
            let error = QueueError::from(continue_error);
            if is_invalid_transition(&error) || !is_turn_taken_refusal(&error) && !is_interrupted {
                return Err(error);
            }
            let current = self.read_item(&opening).await?;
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
        error: QueueError,
    ) {
        if is_invalid_transition(&error) {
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
        let is_interrupted = match read_run_through::<QueueError>(&self.deps.pool, run_id).await {
            Ok(run) => run.is_some_and(|run| run.state == RunState::Interrupted),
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
        let hold = self.deps.session_lock.hold_session(session_id).await;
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

    // Moves the lead items left waiting for `run_id`, which a cut rolled back whole, to the
    // session's next lead run, on `provider_account_id`'s account, and starts that run; a lead run
    // opened since takes them instead. Fails as a read or a write fails.
    async fn queue_rolled_back_run_waiting(
        self: &Arc<Self>,
        session_id: SessionId,
        run_id: RunId,
        provider_account_id: ProviderAccountId,
    ) -> Result<(), QueueError> {
        let next_run_id = {
            let hold = self.hold_session_for_opening(session_id).await;
            let waiting: Vec<QueueItemRecord> = self
                .read_waiting(run_id)
                .await?
                .into_iter()
                .filter(|item| item.child_handle.is_none())
                .collect();
            if waiting.is_empty() {
                None
            } else {
                self.queue_own_run_items(&hold, &waiting, provider_account_id)
                    .await?
            }
        };
        if let Some(next_run_id) = next_run_id {
            self.start(session_id, next_run_id);
        }
        Ok(())
    }

    // Queues the session's next lead run for `own_run_items`, the items left waiting for its
    // interrupted lead run that open a run of their own (its reviews and plan messages, or all of
    // them once a cut rolled that run back whole), pointing each at it, on
    // `provider_account_id`'s account, the one the interrupted run ran on, and answers its id to
    // start; a lead run opened since the interrupted run was read, such as a turn its provider
    // started, takes them instead as a live run, and nothing is answered. Called under `hold`;
    // fails as a read or a write fails.
    pub(super) async fn queue_own_run_items(
        &self,
        hold: &KeyHold<'_, SessionId>,
        own_run_items: &[QueueItemRecord],
        provider_account_id: ProviderAccountId,
    ) -> Result<Option<RunId>, QueueError> {
        let session_id = *hold.key();
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let agent_id = read_lead_agent_through::<QueueError>(&self.deps.pool, session_id).await?;
        let run_config = self.lead_run_config(session_id).await?;
        let queued = lead_run_queued(
            session_id,
            run_id,
            agent_id,
            provider_account_id,
            run_config,
        );
        let now = WireInstant::now();
        let recorder = &self.deps.recorder;
        let mut is_tried_again = false;
        loop {
            let refused = match recorder
                .record_next_run(queued.clone(), own_run_items, &now)
                .await
            {
                Ok(()) => return Ok(Some(run_id)),
                Err(refused) if refused.is_refused() => refused,
                Err(error) => return Err(error.into()),
            };
            // A lead run opened since the read refused the write and takes the items; one that
            // ended between the reads leaves the write or the retarget to try once more.
            if let Some(live_run_id) = self.read_live_lead_run(session_id).await? {
                match recorder
                    .record_retarget(RetargetRun::Live(live_run_id), own_run_items, &now)
                    .await
                {
                    Ok(()) => {
                        self.deps.delivery.hand_waiting(hold, live_run_id).await?;
                        return Ok(None);
                    }
                    Err(retarget) if retarget.is_refused() && !is_tried_again => {}
                    Err(error) => return Err(error.into()),
                }
            } else if is_tried_again {
                return Err(refused.into());
            }
            is_tried_again = true;
        }
    }

    // The session's newest lead run that has not ended.
    async fn read_live_lead_run(&self, session_id: SessionId) -> Result<Option<RunId>, QueueError> {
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
        let hold = self.deps.session_lock.hold_session(session_id).await;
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
    ) -> Result<bool, QueueError> {
        if self.lock().places.contains_key(&run_id) {
            self.resume(run_id);
            return Ok(true);
        }
        match self
            .take_place(
                provider,
                provider_account_id.clone(),
                driver,
                session_id,
                run_id,
            )
            .await?
        {
            Placed::Admitted => Ok(true),
            Placed::Released => Ok(false),
            Placed::TimedOut => {
                let hold = self.deps.session_lock.hold_session(session_id).await;
                let (compactions, rest) = self.partition_held_compactions(run_id).await?;
                for item in rest.iter().filter(|item| item.child_handle.is_none()) {
                    self.record_not_delivered(item, QueueItemNotDeliveredReason::TimedOut {})
                        .await?;
                }
                // The run rests; its held compactions go to a run of their own.
                if !compactions.is_empty()
                    && let Some(own_run_id) = self
                        .queue_own_run_items(&hold, &compactions, provider_account_id)
                        .await?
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
