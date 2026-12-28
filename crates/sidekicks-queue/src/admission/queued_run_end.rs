//! Ends a queued run with the outcomes of its messages in the same write.
//! An unsent hand-over opening returns to the draft with its files and skill picks.

use std::error::Error;
use std::sync::LazyLock;

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::{RunFailureCategory, StopTrigger};
use sidekicks_contracts::run::failure_cause::{DaemonFailureOrigin, RunFailureCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{
    QueueItemDeliveryFailureCause, QueueItemId, QueueItemNotDeliveredReason,
};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::{DriverError, bound_failure_detail};
use sidekicks_provider::driver::error_causes::driver_setup_failure;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_session::draft_store::returned_messages_statement;
use sidekicks_session::interventions::interrupt_queue::QueuedChildStop;
use sidekicks_session::queue_store::{QueueItemBody, QueueItemOutcome, QueueItemRecord};
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::{RunStateReader, read_turn_taken_through};
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::start_request::{
    DaemonStopRefusal, OpeningWithdrawn, RunningCompanions,
};
use sidekicks_session::run::state_change::{RunStateChange, RunWriteCompanions, RunWriteError};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::settle_all::SettleFailures;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventAppendError;

use super::opening::PendingReservation;
use super::{QueueAdmission, TIMED_OUT_DETAIL, is_invalid_transition, log_failure};
use crate::agent_switch::RunHandOver;
use crate::delivery::is_lead_message;
use crate::delivery::run_end::{
    failed_delivery_outcome, failed_delivery_reason, outcome_companions, stop_message_ends,
};
use crate::error::QueueError;
use crate::read;
use crate::recorder::QueueRecordError;

static START_FAILED_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The run could not be started".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

/// A confirmed opening commits with the run even if its driver lost the
/// answer. An unsent switch message keeps the existing draft path.
pub(super) fn opening_delivery<'attempt>(
    item: &'attempt QueueItemRecord,
    run_id: RunId,
    carries_brief: bool,
    receipt: &'attempt mut Option<QueueItemOutcome>,
) -> Option<RunningCompanions<'attempt>> {
    let is_seed = item.body.is_hand_off_seed();
    if !carries_brief
        && !matches!(
            item.body,
            QueueItemBody::Message(_) | QueueItemBody::PlanMessage { .. }
        )
    {
        return None;
    }
    Some(RunningCompanions::Opening(Box::new(move |failure| {
        let outcome = match failure {
            None => QueueItemOutcome::Admitted { run_id },
            Some(error) if OpeningWithdrawn::caused(error) => QueueItemOutcome::Canceled,
            Some(_) if !is_seed && carries_brief => return RunWriteCompanions::default(),
            Some(error) => {
                let uncertain =
                    std::iter::successors(Some(error as &(dyn Error + 'static)), |&cause| {
                        cause.source()
                    })
                    .any(|cause| {
                        matches!(
                            cause.downcast_ref::<DriverError>(),
                            Some(DriverError::Unanswered(_))
                        )
                    });
                if !is_seed && !uncertain {
                    return RunWriteCompanions::default();
                }
                let cause = if uncertain {
                    QueueItemDeliveryFailureCause::ProviderRecordUnreadable
                } else {
                    QueueItemDeliveryFailureCause::StartFailed
                };
                failed_delivery_outcome(item, error, cause)
            }
        };
        let write = outcome_companions([(item, &outcome)], &WireInstant::now())
            .expect("checked ids and bounded delivery errors form a queue event");
        *receipt = Some(outcome);
        write
    })))
}

impl QueueAdmission {
    /// A failed call can still have committed before a terminal hook failed. Only
    /// write separately if neither transition settled this exact opening.
    pub(super) async fn finish_failed_opening(
        &self,
        item: &QueueItemRecord,
        run_id: RunId,
        receipt: QueueItemOutcome,
        error: RunEngineError,
    ) -> Result<(), QueueError> {
        let settled = async {
            let Some(current) = read::item::<QueueError>(&self.deps.pool, item.id).await? else {
                return Ok(());
            };
            if current.target_run_id == Some(run_id) {
                if super::is_waiting(&current) {
                    self.deps
                        .recorder
                        .record_outcome(item, receipt.clone(), &WireInstant::now())
                        .await?;
                } else {
                    self.deps.recorder.raise_outcome(item, &receipt);
                }
            }
            Ok::<_, QueueError>(())
        }
        .await;
        // End settlement can still write a confirmed admission after a storage failure.
        if settled.is_ok() || !matches!(receipt, QueueItemOutcome::Admitted { .. }) {
            self.deps.openings.remove(run_id);
        }
        match settled {
            Ok(()) if OpeningWithdrawn::caused(&error) => Ok(()),
            Ok(()) => Err(error.into()),
            Err(cleanup) => Err(QueueError::Unsettled(Box::new(CleanupFailures::new(
                error.into(),
                vec![cleanup],
                "settling the opening",
            )))),
        }
    }

    /// Settles a rejected destination under the caller's switch lock if still pending.
    /// A failed switch returns an unsent opening to the draft and leaves compactions queued.
    pub(super) async fn fail_admission(
        &self,
        session_id: SessionId,
        run_id: RunId,
        pending: PendingReservation<'_>,
        hand_over: Option<&RunHandOver>,
        error: Option<QueueError>,
    ) -> Result<(), QueueError> {
        let switch_failed = hand_over.is_some() || matches!(error, Some(QueueError::Switch(_)));
        if switch_failed {
            self.deps.provider_sessions.refuse_stopping(session_id)?;
            if read::run_state(&self.deps.pool, run_id).await? != Some(RunState::Queued) {
                return Ok(());
            }
            if let Some(hand_over) = hand_over
                && !read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await?
            {
                hand_over.settle(false).await?;
            }
        } else if let Some(error) = error {
            return Err(error);
        }
        let hold = self.deps.session_lock.hold_checked(session_id).await?;
        if read_turn_taken_through::<QueueError>(&self.deps.pool, run_id).await? {
            return self.yield_queued_run(&hold, run_id).await;
        }
        let (_, messages) = self.partition_held_compactions(run_id).await?;
        let returned = if switch_failed {
            self.deps
                .openings
                .take_unsent(pending, &messages)
                .filter(|item| is_lead_message(item) && !self.deps.delivery.is_handed(&item.id))
                .map(|item| item.id)
        } else {
            drop(pending);
            None
        };
        self.end_waiting_undelivered(
            &hold,
            run_id,
            messages,
            returned,
            error
                .as_ref()
                .map(|error| error as &(dyn Error + Send + Sync + 'static)),
        )
        .await?;
        error.map_or(Ok(()), Err)
    }

    /// A failed start ends the queued run with all its waiting messages, unless an interrupt or
    /// the daemon's stop already owns its outcome.
    pub(super) async fn settle_failed_start(
        &self,
        session_id: SessionId,
        run_id: RunId,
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
        let state = match read::run_state(&self.deps.pool, run_id).await {
            Ok(state) => state,
            Err(read) => {
                log_failure(
                    session_id,
                    run_id,
                    &read,
                    "reading a run after its failed start",
                );
                None
            }
        };
        if state == Some(RunState::Interrupted) {
            return;
        }
        // A start the daemon's stop refused is no failure: its run stays `starting` for the stop's
        // settle or the next start's.
        if DaemonStopRefusal::is_among_causes(&error) {
            tracing::info!(
                session_id = %session_id,
                run_id = %run_id,
                "a queued run's start was refused by the daemon's stop"
            );
            return;
        }
        log_failure(session_id, run_id, &error, "starting a queued run failed");
        if state != Some(RunState::Queued) {
            return;
        }
        if let Err(end_error) = self.fail_queued_start(session_id, run_id, &error).await {
            log_failure(
                session_id,
                run_id,
                &end_error,
                "ending a run after its failed start failed",
            );
        }
    }

    /// Release the start reservation and return undelivered messages under the session lock.
    pub(super) async fn fail_queued_start(
        &self,
        session_id: SessionId,
        run_id: RunId,
        error: &(dyn Error + Send + Sync + 'static),
    ) -> Result<(), QueueError> {
        self.release(run_id);
        let hold = self.deps.session_lock.hold_checked(session_id).await?;
        let waiting = self.read_waiting(run_id).await?;
        self.end_waiting_undelivered(&hold, run_id, waiting, None, Some(error))
            .await
    }

    /// Ends the queued run `run_id` `stopped`, quietly, once the person removed every message it
    /// was queued for or its held compactions took every item, with `outcomes` and `statements`
    /// in the same write. Called under `hold`; fails with the write's refusal when the run or one
    /// of the messages has left `queued`.
    pub(crate) async fn stop_emptied_run(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        outcomes: Vec<(QueueItemRecord, QueueItemOutcome)>,
        statements: Vec<WriteStatement>,
    ) -> Result<(), QueueError> {
        self.end_queued_run(
            hold,
            RunStateChange::messages_removed(run_id),
            outcomes,
            statements,
            None,
        )
        .await
    }

    /// A late stop took back the queued successor's last messages. Write their draft
    /// return and the stop together so a retry never finds a run without an opening.
    pub(crate) async fn return_emptied_run(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        returned: &[QueueItemRecord],
    ) -> Result<(), QueueError> {
        let ends =
            stop_message_ends(returned, &WireInstant::now()).map_err(QueueRecordError::from)?;
        self.commit_queued_end(
            hold,
            RunStateChange::messages_removed(run_id),
            ends,
            returned,
        )
        .await
    }

    /// Stops a queued helper or an unclaimed bridge restart with its canceled opening.
    /// A start that got there first must instead be interrupted by its driver.
    pub(crate) async fn stop_queued_child(
        &self,
        session_id: SessionId,
        run_id: RunId,
        cancel: Option<AppendCancellation>,
    ) -> Result<QueuedChildStop, QueueError> {
        let stopped = RunStateEntry::Stopped {
            intended_close: None,
            trigger: Some(StopTrigger::StopAll),
        };
        let mut end = RunStateChange::new(run_id, stopped);
        let (hold, run) = loop {
            let hold = self.deps.session_lock.hold_checked(session_id).await?;
            let run = self
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, QueueError>(RunStateReader::new(reader).read_run_parentage(&run_id)?)
                })
                .await?;
            // A continue stays interrupted until the driver accepts its opening. After
            // the claim, settle off the hold and recheck even if the start failed.
            if run
                .as_ref()
                .is_some_and(|run| run.state == RunState::Interrupted)
                && self.is_starting(run_id)
                && self.deps.openings.get(run_id).is_some()
            {
                drop(hold);
                self.settled(run_id).await;
                continue;
            }
            break (hold, run);
        };
        let waiting = self.read_waiting(run_id).await?;
        if let Some(run) = run
            && run.state == RunState::Interrupted
        {
            if run.reached_by != Some(ChildRunProvenance::BridgeRun) || waiting.is_empty() {
                return Ok(QueuedChildStop::Started);
            }
            if self.deps.delivery.is_held_for_interrupt(run_id)
                || self.deps.delivery.has_pending_receipt(run_id)
                || waiting.iter().any(|item| {
                    self.deps.delivery.is_reserved(item) || self.deps.delivery.is_handed(&item.id)
                })
            {
                return Err(QueueError::SettlementPending(run_id));
            }
            end.expected_state = Some(RunState::Interrupted);
        }
        let outcomes = waiting
            .into_iter()
            .map(|item| (item, QueueItemOutcome::Canceled))
            .collect();
        match self
            .end_queued_run(&hold, end, outcomes, Vec::new(), cancel)
            .await
        {
            Ok(()) => Ok(QueuedChildStop::Stopped),
            Err(QueueError::Engine(error)) if failed_after_end(&error) => {
                tracing::error!(
                    %run_id,
                    error = &error as &(dyn Error + 'static),
                    "the queued run stopped but releasing its resources failed"
                );
                Ok(QueuedChildStop::StoppedWithCleanupFailure)
            }
            Err(QueueError::Engine(RunEngineError::Change(RunWriteError::Append(error))))
                if matches!(
                    error.as_ref(),
                    SessionEventAppendError::Append(EventAppendError::Canceled)
                ) =>
            {
                Ok(QueuedChildStop::Canceled)
            }
            Err(QueueError::Engine(RunEngineError::Refused(
                RunRefusal::InvalidTransition { .. } | RunRefusal::AlreadyEnded { .. },
            ))) => Ok(QueuedChildStop::Started),
            Err(error) => Err(error),
        }
    }

    /// Ends the queued run `run_id` `stopped`, quietly, for a newer lead run, a turn its provider
    /// started, that took the session's turn: what waits for it goes on at that end as any ended
    /// run's leftovers do, into that run while it lives. Called under `hold`; a run an interrupt
    /// ended or moved on first keeps that, and fails as the write fails otherwise.
    pub(super) async fn yield_queued_run(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<(), QueueError> {
        let stopped = RunStateEntry::Stopped {
            intended_close: None,
            trigger: Some(StopTrigger::TurnTaken),
        };
        let end = RunStateChange::new(run_id, stopped);
        let ended = self
            .end_queued_run(hold, end, Vec::new(), Vec::new(), None)
            .await;
        if let Err(QueueError::Engine(RunEngineError::Refused(
            RunRefusal::InvalidTransition { .. } | RunRefusal::AlreadyEnded { .. },
        ))) = &ended
        {
            return Ok(());
        }
        ended
    }

    /// Ends the queued run and its waiting items in one write, returning an unsent hand-over
    /// message to the draft. Fails without changing the draft if the run or a message moved.
    pub(super) async fn end_waiting_undelivered(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        waiting: Vec<QueueItemRecord>,
        returned: Option<QueueItemId>,
        error: Option<&(dyn Error + Send + Sync + 'static)>,
    ) -> Result<(), QueueError> {
        let (reason, cause) = start_failure(error);
        let mut statements = Vec::new();
        let outcomes = waiting
            .into_iter()
            .map(|item| {
                let outcome = if Some(item.id) == returned
                    && let Some(message) = item.person_message()
                {
                    statements.extend(returned_messages_statement(
                        hold.key(),
                        &[message],
                        &WireInstant::now(),
                    ));
                    QueueItemOutcome::Canceled
                } else {
                    QueueItemOutcome::NotDelivered {
                        reason: reason.clone(),
                    }
                };
                (item, outcome)
            })
            .collect();
        let failed = RunStateEntry::Failed {
            intended_close: None,
            failure_cause: Some(cause),
            provider_failure_detail: None,
            process_exit: None,
        };
        let end = RunStateChange {
            failure_category: Some(RunFailureCategory::SetupFailure),
            ..RunStateChange::new(run_id, failed)
        };
        let result = self
            .end_queued_run(hold, end, outcomes, statements, None)
            .await;
        // A terminal release can fail after the draft and queue outcomes committed.
        if let Some(returned) = returned
            && (result.is_ok()
                || matches!(&result,Err(QueueError::Engine(error)) if failed_after_end(error)))
        {
            self.deps.delivery.forget(&[returned]);
        }
        result
    }

    /// Moves `item` to not delivered for `reason`, in a write of its own. Fails as the write
    /// fails.
    pub(super) async fn record_not_delivered(
        &self,
        item: &QueueItemRecord,
        reason: QueueItemNotDeliveredReason,
    ) -> Result<(), QueueError> {
        self.deps
            .recorder
            .record_outcome(
                item,
                QueueItemOutcome::NotDelivered { reason },
                &WireInstant::now(),
            )
            .await?;
        Ok(())
    }

    /// Moves `opening`, whose turn's start or continue failed with `error`, out of the queue in a
    /// write of its own: a person's message the provider refused as longer than it takes in one
    /// message is handed back, anything else not delivered for `cause`. Fails as the write fails.
    pub(super) async fn record_failed_opening(
        &self,
        opening: &QueueItemRecord,
        error: &(dyn Error + Send + Sync + 'static),
        cause: QueueItemDeliveryFailureCause,
    ) -> Result<(), QueueError> {
        self.deps
            .recorder
            .record_outcome(
                opening,
                failed_delivery_outcome(opening, error, cause),
                &WireInstant::now(),
            )
            .await?;
        Ok(())
    }

    // Writes the end from queued or interrupted with the outcomes and statements, then
    // releases the run's place and raises the messages' queues.
    async fn end_queued_run(
        &self,
        hold: &KeyHold<'_, SessionId>,
        end: RunStateChange,
        outcomes: Vec<(QueueItemRecord, QueueItemOutcome)>,
        statements: Vec<WriteStatement>,
        cancel: Option<AppendCancellation>,
    ) -> Result<(), QueueError> {
        let mut companions = outcome_companions(
            outcomes.iter().map(|(item, outcome)| (item, outcome)),
            &WireInstant::now(),
        )
        .map_err(QueueRecordError::from)?;
        companions.cancel_before_queue = cancel;
        companions.statements.extend(statements);
        let items: Vec<QueueItemRecord> = outcomes.into_iter().map(|(item, _)| item).collect();
        self.commit_queued_end(hold, end, companions, &items).await
    }

    async fn commit_queued_end(
        &self,
        _hold: &KeyHold<'_, SessionId>,
        mut end: RunStateChange,
        companions: RunWriteCompanions,
        items: &[QueueItemRecord],
    ) -> Result<(), QueueError> {
        end.expected_state.get_or_insert(RunState::Queued);
        let run_id = end.run_id;
        let result = self.deps.engine.transition(end, companions).await;
        if result.is_ok() || result.as_ref().is_err_and(failed_after_end) {
            self.release(run_id);
            self.deps.recorder.raise_committed(items, false);
        }
        result.map(drop).map_err(QueueError::from)
    }
}

// The terminal transition writes the run and its queue items before it releases
// interrupt holds or runs terminal hooks. Multiple failures can be nested.
fn failed_after_end(error: &RunEngineError) -> bool {
    if let RunEngineError::Several(failures) = error {
        return match failures.as_ref() {
            SettleFailures::One(error) => failed_after_end(error),
            SettleFailures::Many { failures, .. } => failures.iter().all(failed_after_end),
        };
    }
    matches!(
        error,
        RunEngineError::Released(_) | RunEngineError::InterruptRelease { .. }
    )
}

fn start_failure(
    error: Option<&(dyn Error + Send + Sync + 'static)>,
) -> (QueueItemNotDeliveredReason, RunFailureCause) {
    let setup = |message| RunFailureCause::SetupFailed {
        origin: DaemonFailureOrigin::Value,
        code: None,
        message,
    };
    match error {
        Some(error) => (
            failed_delivery_reason(QueueItemDeliveryFailureCause::StartFailed, Some(error)),
            driver_setup_failure(error).unwrap_or_else(|| {
                setup(bound_failure_detail(
                    &describe_error(error),
                    START_FAILED_FALLBACK.clone(),
                ))
            }),
        ),
        None => (
            QueueItemNotDeliveredReason::TimedOut {},
            setup(TIMED_OUT_DETAIL.clone()),
        ),
    }
}
