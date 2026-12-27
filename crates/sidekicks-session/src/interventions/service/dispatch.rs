//! Dispatch to the provider and interpret its answer before the service commits an outcome.

use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, InterruptScope, InterventionId, InterventionState,
};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, FasterModelRetryOutcome, FasterModelRetryParams, InterruptPayload,
    InterruptPendingChoice, InterventionResultStatus,
};
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::run_statement;

use super::errors::DispatchError;
use super::request::{interrupt_choice_of, interrupt_keys, interrupt_reason};
use super::{
    DispatchOutcome, Dispatched, InterventionService, InterventionTarget, Resolution, Verdict,
};
use crate::driver_resolution::read_run_driver;
use crate::interventions::limit_stop::mint_client_key;
use crate::interventions::store::{read_intervention, run_at_scope_statement};
use crate::run::engine::InterruptRoute;
use crate::run::read::safe_run_version;

impl InterventionService {
    /// Dispatches the accepted request once, telling an answer from a throw and from a dispatch
    /// the provider got with no answer back.
    pub(super) async fn dispatch_once(
        &self,
        target: &InterventionTarget,
        request: &AgentRunInterveneRequest,
        reorders_waiting: bool,
        scope: Option<InterruptScope>,
    ) -> Dispatched {
        let scoped = scope.is_some();
        match self
            .dispatch(target, request, reorders_waiting, scope)
            .await
        {
            Err(DispatchError::RunContinued) if scoped => {
                Dispatched::Answered(DispatchOutcome::Unapplied(Resolution::Expired))
            }
            Ok(outcome) => Dispatched::Answered(outcome),
            Err(DispatchError::Driver(DriverError::Unanswered(unanswered))) => {
                tracing::info!(
                    intervention_id = %target.intervention_id,
                    error = &*unanswered as &(dyn std::error::Error + 'static),
                    "the provider got the intervention with no answer back"
                );
                Dispatched::Unanswered
            }
            Err(dispatch) => Dispatched::Threw(dispatch),
        }
    }

    // Sends a person's request to whatever carries it out, exactly once.
    async fn dispatch(
        &self,
        target: &InterventionTarget,
        request: &AgentRunInterveneRequest,
        reorders_waiting: bool,
        scope: Option<InterruptScope>,
    ) -> Result<DispatchOutcome, DispatchError> {
        match request {
            AgentRunInterveneRequest::FasterModelRetry {
                target_run_id,
                expected_turn_id,
                model,
                ..
            } => {
                let Some(change) = self
                    .engine
                    .retry_model_change(target.session_id, *target_run_id, model.clone())
                    .await?
                else {
                    return Ok(DispatchOutcome::Unapplied(Resolution::Expired));
                };
                let driver =
                    read_run_driver::<DispatchError>(&self.pool, &self.providers, *target_run_id)
                        .await?;
                let retried = driver
                    .retry_turn_on_faster_model(FasterModelRetryParams {
                        session_id: target.session_id,
                        run_id: *target_run_id,
                        expected_turn_id: expected_turn_id.as_str().to_owned(),
                        model: model.clone(),
                    })
                    .await
                    .map_err(DispatchError::Driver)?;
                match retried {
                    FasterModelRetryOutcome::Applied {} => {
                        Ok(DispatchOutcome::Carried(Verdict::Retried(change)))
                    }
                    FasterModelRetryOutcome::Rejected { rejection_reason } => {
                        let reason =
                            cut_to_code_points(&rejection_reason, PROVIDER_WIRE_HANDLE_MAX_LEN);
                        FreeFormText::new(reason.to_owned())
                            .map(|reason| DispatchOutcome::Unapplied(Resolution::Rejected(reason)))
                            .map_err(DispatchError::RejectionReason)
                    }
                }
            }
            AgentRunInterveneRequest::Interrupt(interrupt) => {
                let (run_id, expected_run_version, key) = interrupt_keys(interrupt);
                let choice = interrupt_choice_of(interrupt);
                // A stop never reaches a driver that does not have the run.
                match self.engine.route_interrupt(run_id).await? {
                    InterruptRoute::Claimed => Ok(DispatchOutcome::Carried(Verdict::Applied {
                        canceled: Vec::new(),
                    })),
                    InterruptRoute::Ended => Ok(DispatchOutcome::Unapplied(Resolution::Expired)),
                    InterruptRoute::Driver => self
                        .interrupt_through_driver(
                            run_id,
                            Some((target.intervention_id, scope)),
                            expected_run_version,
                            key.clone(),
                            InterruptPayload {
                                pending: choice.pending,
                                reorders_waiting,
                                reason: interrupt_reason(interrupt).cloned(),
                            },
                        )
                        .await
                        .map(DispatchOutcome::Carried),
                }
            }
        }
    }

    /// Has the driver of `run_id` interrupt its turn with `payload` and answers its verdict.
    /// Fails as the driver's resolution or the driver fails.
    async fn interrupt_through_driver(
        &self,
        run_id: RunId,
        accepted: Option<(InterventionId, Option<InterruptScope>)>,
        expected_run_version: SafeInt<0>,
        client_idempotency_key: ClientUuid,
        payload: InterruptPayload,
    ) -> Result<Verdict, DispatchError> {
        let driver = read_run_driver::<DispatchError>(&self.pool, &self.providers, run_id).await?;
        // Routing can wait through a start or continue. An end that settled this request
        // while we waited must win, even when another turn reuses the same run.
        if let Some((id, scope)) = accepted
            && !self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    if let Some(scope) = scope {
                        let guard = run_at_scope_statement(
                            &run_id,
                            i64::from(expected_run_version),
                            Some(&scope),
                        );
                        if run_statement(&snapshot, &guard)?.row_count != 1 {
                            return Ok::<_, DispatchError>(false);
                        }
                    }
                    let accepted = read_intervention(&snapshot, &id)?
                        .is_some_and(|row| row.state == InterventionState::Accepted);
                    snapshot.commit()?;
                    Ok(accepted)
                })
                .await?
        {
            return Err(DispatchError::RunContinued);
        }
        let answered = driver
            .apply_intervention(ApplyInterventionParams::Interrupt {
                target_run_id: run_id,
                expected_run_version,
                client_idempotency_key,
                payload,
            })
            .await
            .map_err(DispatchError::Driver)?;
        let canceled = answered.canceled;
        Ok(match answered.status {
            InterventionResultStatus::Applied => Verdict::Applied { canceled },
            InterventionResultStatus::Degraded => Verdict::Degraded {
                fallback_action: answered.fallback_action,
                canceled,
            },
        })
    }

    /// Cuts the turn of `run_id` for the daemon's own interrupt, at a limit or for an undo, the
    /// waiting messages left waiting: nothing for a run the engine claimed or that ended meanwhile,
    /// else the driver's interrupt at `run_version` under a fresh key. Fails as the route or the
    /// driver fails.
    pub(in crate::interventions) async fn interrupt_keeping_waiting(
        &self,
        run_id: RunId,
        run_version: i64,
    ) -> Result<Verdict, DispatchError> {
        match self.engine.route_interrupt(run_id).await? {
            InterruptRoute::Claimed | InterruptRoute::Ended => Ok(Verdict::Applied {
                canceled: Vec::new(),
            }),
            InterruptRoute::Driver => {
                self.interrupt_through_driver(
                    run_id,
                    None,
                    safe_run_version(run_version),
                    mint_client_key(),
                    InterruptPayload {
                        pending: InterruptPendingChoice::KeepWaiting,
                        reorders_waiting: false,
                        reason: None,
                    },
                )
                .await
            }
        }
    }
}
