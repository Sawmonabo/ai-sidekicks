//! The run engine as the drivers' run host: each call a driver makes through its port, its
//! failure handed over whole but a daemon turn refused for a held turn, given way to a newer lead
//! run or refused by its binding, which reaches the driver typed, and the stored leg a driver
//! reads read through the engine's pool, and a run's reached token limit read from the engine's
//! live state.

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::RunLimit;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queued::{RunSettingSource, RunSettingSources};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::run_control::DaemonTurnBindingError;
use sidekicks_provider::driver::session_messages::RequestNotSent;
use sidekicks_provider::port::run_host::{
    AgentRounds, DaemonTurnHeld, LowerCreditModelOffer, RunHost, RunHostError, UsageLead,
    UsageReading, UsageWrite,
};
use sidekicks_provider::run::delivery::RunMarker;
use sidekicks_provider::run::start_request::DaemonTurnStartRequest;
use sidekicks_provider::run::state_entry::ProviderProcessExit;
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, StartedTurn, TurnOutcome};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::SettleFailures;

use crate::run::daemon_turn::DaemonTurnQueueError;
use crate::run::engine::RunEngine;
use crate::run::engine::errors::RunEngineError;
use crate::run::refusals::RunRefusal;
use crate::run::stored_leg::{read_agent_leg, read_lead_leg};

impl RunHost for RunEngine {
    fn usage_notice(
        &self,
        lead: UsageLead,
        change: Option<UsageWrite>,
    ) -> BoxFuture<'_, Result<Option<UsageReading>, RunHostError>> {
        self.session_usage_notice(lead, change).boxed()
    }

    fn offer_lower_credit_model(
        &self,
        offer: LowerCreditModelOffer,
    ) -> BoxFuture<'_, Result<(), RunHostError>> {
        self.post_lower_credit_model(offer).boxed()
    }

    fn start_turn(
        &self,
        run_id: RunId,
        provider_turn_id: Option<ProviderTurnId>,
        step_bound: Option<SafeInt<1>>,
        opening: Option<QueueItemId>,
    ) -> BoxFuture<'_, Result<Option<StartedTurn>, RunHostError>> {
        async move {
            Ok(
                RunEngine::start_turn(self, run_id, None, provider_turn_id, step_bound, opening)
                    .await?,
            )
        }
        .boxed()
    }

    fn count_step(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>> {
        let engine = self.shared();
        async move { Ok(engine.count_step(run_id).await?) }.boxed()
    }

    fn record_turn_end(
        &self,
        run_id: RunId,
        turn_end: ProviderTurnEnd,
    ) -> BoxFuture<'_, Result<bool, RunHostError>> {
        let engine = self.shared();
        async move {
            let written = engine.record_turn_end(run_id, turn_end).await?;
            Ok(written.log_resend_failure(run_id))
        }
        .boxed()
    }

    fn record_daemon_turn_end(
        &self,
        run_id: RunId,
        turn_number: SafeInt<1>,
        outcome: TurnOutcome,
    ) -> BoxFuture<'_, Result<bool, RunHostError>> {
        async move {
            Ok(RunEngine::record_daemon_turn_end(self, run_id, turn_number, outcome).await?)
        }
        .boxed()
    }

    fn record_turn_effort(
        &self,
        run_id: RunId,
        version: i64,
        effort: ProviderToken,
    ) -> BoxFuture<'_, Result<(), RunHostError>> {
        async move {
            let marker = RunMarker::EffortReported {
                run_id,
                model_id: None,
                effort: Some(effort),
                setting_sources: RunSettingSources {
                    model: None,
                    effort: Some(RunSettingSource::Execution),
                },
            };
            self.append_run_marker(marker, Some(version)).await?;
            Ok(())
        }
        .boxed()
    }

    fn record_settled_output_speed(
        &self,
        session_id: SessionId,
        run_id: RunId,
        state: ProviderOutputSpeedState,
    ) -> BoxFuture<'_, Result<(), RunHostError>> {
        async move {
            Ok(RunEngine::record_settled_output_speed(self, session_id, run_id, &state).await?)
        }
        .boxed()
    }

    fn start_daemon_turn(
        &self,
        request: DaemonTurnStartRequest,
    ) -> BoxFuture<'_, Result<RunId, RunHostError>> {
        async move {
            RunEngine::start_daemon_turn(self, request)
                .await
                .map_err(daemon_turn_failure)
        }
        .boxed()
    }

    fn end_turn_on_process_exit(
        &self,
        run_id: RunId,
        process_exit: ProviderProcessExit,
    ) -> BoxFuture<'_, Result<(), RunHostError>> {
        async move { Ok(RunEngine::end_turn_on_process_exit(self, run_id, process_exit).await?) }
            .boxed()
    }

    fn end_turn_on_close(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>> {
        async move { Ok(RunEngine::end_turn_on_close(self, run_id).await?) }.boxed()
    }

    fn end_run_on_turn_gone(&self, run_id: RunId) -> BoxFuture<'_, Result<(), RunHostError>> {
        async move { Ok(RunEngine::end_run_on_turn_gone(self, run_id).await?) }.boxed()
    }

    fn read_session_leg(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        independent_agent: Option<AgentId>,
    ) -> BoxFuture<'_, Result<Option<RuntimeBinding>, RunHostError>> {
        async move {
            let damaged = self.read_damaged_from_sequence.as_ref();
            Ok(match independent_agent {
                Some(agent) => {
                    read_agent_leg(&self.pool, damaged, session_id, agent, provider).await?
                }
                None => read_lead_leg(&self.pool, damaged, session_id, Some(provider)).await?,
            })
        }
        .boxed()
    }

    fn count_agent_round(&self, run_id: RunId, cap: SafeInt<1>, response_id: Option<&str>) {
        lock(&self.live)
            .agent_rounds
            .entry(run_id)
            .or_insert_with(|| AgentRounds::new(cap))
            .count(response_id);
    }

    fn has_reached_turn_cap(&self, run_id: RunId) -> bool {
        lock(&self.live)
            .agent_rounds
            .get(&run_id)
            .is_some_and(AgentRounds::is_at_cap)
    }

    // From the stop that reaches the limit, through the hand of its interrupt or its helper's
    // stop, until the run ends.
    fn has_reached_token_limit(&self, run_id: RunId) -> bool {
        let live = lock(&self.live);
        live.token_limit_handed_runs.contains(&run_id)
            || live
                .reached_limits
                .contains(&(run_id, RunLimit::TokenLimit))
    }
}

// A daemon turn refused because the session's turn is held, or that gave way to a newer lead run
// holding it, reaches the driver as [`DaemonTurnHeld`], and one its binding refused, or found no
// process for, as that [`DaemonTurnBindingError`], so it can tell either from a failure; any other
// error goes whole.
fn daemon_turn_failure(error: RunEngineError) -> RunHostError {
    if let RunEngineError::DaemonTurn(queue_error) = &error
        && let DaemonTurnQueueError::Refused(RunRefusal::SessionTurnHeld { session_id, .. }) =
            &**queue_error
    {
        return Box::new(DaemonTurnHeld {
            session_id: *session_id,
        });
    }
    if let RunEngineError::Refused(RunRefusal::TurnTaken { session_id, .. }) = &error {
        return Box::new(DaemonTurnHeld {
            session_id: *session_id,
        });
    }
    // Multiple failures have no single source. Preserve the original driver's
    // proof of non-delivery alongside the complete set of cleanup failures.
    if let RunEngineError::Several(errors) = &error
        && let SettleFailures::Many { failures, .. } = errors.as_ref()
        && let Some(primary @ RunEngineError::Driver { .. }) = failures.first()
        && let Some(proof) = RequestNotSent::find(primary)
    {
        return Box::new(RequestNotSent {
            message_id: proof.message_id,
            retry: proof.retry,
            cause: Box::new(error),
        });
    }
    let RunEngineError::Driver { run_id, source } = error else {
        return Box::new(error);
    };
    match source.downcast::<DaemonTurnBindingError>() {
        Ok(binding)
            if matches!(
                *binding,
                DaemonTurnBindingError::Refused { .. }
                    | DaemonTurnBindingError::NoProviderSession { .. }
            ) =>
        {
            binding as RunHostError
        }
        Ok(binding) => Box::new(RunEngineError::Driver {
            run_id,
            source: binding,
        }),
        Err(source) => Box::new(RunEngineError::Driver { run_id, source }),
    }
}
