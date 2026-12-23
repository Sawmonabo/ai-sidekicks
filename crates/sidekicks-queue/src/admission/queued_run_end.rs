//! The end of a run that never left `queued`: stopped once the person removed every message it
//! waited for, stopped once a newer lead run, a turn its provider started, took the session's turn,
//! or failed with every message not delivered, the messages' outcomes in the run's own write; and
//! a single message's move to not delivered, or, where the provider refused its turn's start as too
//! long, back to the person.

use std::error::Error;
use std::sync::LazyLock;

use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::{RunFailureCategory, StopTrigger};
use sidekicks_contracts::run::failure_cause::{DaemonFailureOrigin, RunFailureCause};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemDeliveryFailureCause, QueueItemNotDeliveredReason};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::bound_failure_detail;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_session::queue_store::{QueueItemOutcome, QueueItemRecord};
use sidekicks_session::run::engine::errors::RunEngineError;
use sidekicks_session::run::read::read_run_through;
use sidekicks_session::run::refusals::RunRefusal;
use sidekicks_session::run::start_request::DaemonStopRefusal;
use sidekicks_session::run::state_change::RunStateChange;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::statement::WriteStatement;

use super::{QueueAdmission, is_invalid_transition, log_failure};
use crate::delivery::run_end::{
    failed_delivery_outcome, failed_delivery_reason, outcome_companions,
};
use crate::error::QueueError;
use crate::recorder::QueueRecordError;

static START_FAILED_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("The run could not be started".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

impl QueueAdmission {
    /// A failed start ends the queued run with all its waiting messages, unless an interrupt or
    /// the daemon's stop already owns its outcome.
    pub(super) async fn settle_failed_start(
        &self,
        session_id: SessionId,
        run_id: RunId,
        error: QueueError,
    ) {
        if is_invalid_transition(&error) {
            return;
        }
        let state = match read_run_through::<QueueError>(&self.deps.pool, run_id).await {
            Ok(run) => run.map(|run| run.state),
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

    async fn fail_queued_start(
        &self,
        session_id: SessionId,
        run_id: RunId,
        error: &(dyn Error + Send + Sync + 'static),
    ) -> Result<(), QueueError> {
        self.release(run_id);
        let detail = bound_failure_detail(&describe_error(error), START_FAILED_FALLBACK.clone());
        let hold = self.deps.session_lock.hold_session(session_id).await;
        let waiting = self.read_waiting(run_id).await?;
        let reason =
            failed_delivery_reason(QueueItemDeliveryFailureCause::StartFailed, Some(error));
        self.end_waiting_undelivered(&hold, run_id, waiting, reason, detail)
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
        let stopped = RunStateEntry::Stopped {
            intended_close: None,
            trigger: Some(StopTrigger::MessagesRemoved),
        };
        let end = RunStateChange::new(run_id, stopped);
        self.end_queued_run(hold, end, outcomes, statements).await
    }

    /// Stops a queued helper in the same write as its canceled opening. A start that got there
    /// first must instead be interrupted by its driver.
    pub(crate) async fn stop_queued_child(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> Result<bool, QueueError> {
        let stopped = RunStateEntry::Stopped {
            intended_close: None,
            trigger: Some(StopTrigger::StopAll),
        };
        let outcomes = self
            .read_waiting(run_id)
            .await?
            .into_iter()
            .map(|item| (item, QueueItemOutcome::Canceled))
            .collect();
        match self
            .end_queued_run(
                hold,
                RunStateChange::new(run_id, stopped),
                outcomes,
                Vec::new(),
            )
            .await
        {
            Ok(()) => Ok(true),
            Err(QueueError::Engine(RunEngineError::Refused(
                RunRefusal::InvalidTransition { .. } | RunRefusal::AlreadyEnded { .. },
            ))) => Ok(false),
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
        let ended = self.end_queued_run(hold, end, Vec::new(), Vec::new()).await;
        if let Err(QueueError::Engine(RunEngineError::Refused(
            RunRefusal::InvalidTransition { .. } | RunRefusal::AlreadyEnded { .. },
        ))) = &ended
        {
            return Ok(());
        }
        ended
    }

    /// Ends the queued run `run_id` failed in setup, `detail` saying why, with each of `waiting`,
    /// items waiting for it, not delivered for `reason` in the same write. Called under `hold`;
    /// fails as the write fails.
    pub(super) async fn end_waiting_undelivered(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        waiting: Vec<QueueItemRecord>,
        reason: QueueItemNotDeliveredReason,
        detail: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    ) -> Result<(), QueueError> {
        let outcomes = waiting
            .into_iter()
            .map(|item| {
                let outcome = QueueItemOutcome::NotDelivered {
                    reason: reason.clone(),
                };
                (item, outcome)
            })
            .collect();
        let failed = RunStateEntry::Failed {
            intended_close: None,
            failure_cause: Some(RunFailureCause::SetupFailed {
                origin: DaemonFailureOrigin::Value,
                code: None,
                message: detail,
            }),
            provider_failure_detail: None,
            process_exit: None,
        };
        let end = RunStateChange {
            failure_category: Some(RunFailureCategory::SetupFailure),
            ..RunStateChange::new(run_id, failed)
        };
        self.end_queued_run(hold, end, outcomes, Vec::new()).await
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

    // Writes `end`, expected from `queued`, with each of `outcomes` and then `statements` in the
    // same write, then releases the run's place and raises the messages' queues.
    async fn end_queued_run(
        &self,
        _hold: &KeyHold<'_, SessionId>,
        mut end: RunStateChange,
        outcomes: Vec<(QueueItemRecord, QueueItemOutcome)>,
        statements: Vec<WriteStatement>,
    ) -> Result<(), QueueError> {
        end.expected_state = Some(RunState::Queued);
        let run_id = end.run_id;
        let mut companions = outcome_companions(
            outcomes.iter().map(|(item, outcome)| (item, outcome)),
            &WireInstant::now(),
        )
        .map_err(QueueRecordError::from)?;
        companions.statements.extend(statements);
        self.deps.engine.transition(end, companions).await?;
        self.release(run_id);
        let items: Vec<QueueItemRecord> = outcomes.into_iter().map(|(item, _)| item).collect();
        self.deps.recorder.raise_committed(&items, false);
        Ok(())
    }
}
