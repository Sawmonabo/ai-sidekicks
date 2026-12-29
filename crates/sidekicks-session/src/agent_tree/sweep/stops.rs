//! The stops a sweep sends: every descendant it lists is stopped at once, a helper by its
//! provider's driver and a bridged or workflow run by the run engine's interrupt, each under its
//! own driver's deadline and each answering its own outcome; nothing is atomic.

use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::agent::tree::AgentTreeMember;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::children::{
    ChildStopOutcome, ChildStoppedState, stop_failure_reason,
};
use sidekicks_contracts::run::events::InterventionActor;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, AgentRunInterveneResponse, InterventionInterruptRequest,
    InterventionState,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::run::subagent::{SubagentId, SubagentLifecyclePayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::run_control::{HelperStopOutcome, HelperStopParams};
use sidekicks_std::error_description::describe_error;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};

use crate::agent_tree::read::AgentTreeReadError;
use crate::agent_tree::sweep::{Descendant, DescendantStop, SweepRoot, read_descendants};
use crate::interventions::interrupt_queue::QueuedChildStop;
use crate::interventions::limit_stop::mint_client_key;
use crate::interventions::service::errors::{InterventionError, driver_failure_text};
use crate::interventions::service::{InterruptAdmission, InterventionService};
use crate::run::engine::errors::RunEngineError;
use crate::run::read::{read_run_through, safe_run_version};

/// Why a sweep stopped nothing: the session's agents could not be read. A stop that fails is its
/// descendant's own `failed` outcome, never this.
#[derive(Debug, thiserror::Error)]
pub enum AgentTreeSweepError {
    /// The session's tree or a listed run's agent could not be read.
    #[error("the session's agents could not be read")]
    Read(#[from] AgentTreeReadError),
    /// The read did not reach a connection.
    #[error("the session's agents could not be read: the read pool did not run it")]
    Pool(#[from] DatabaseReadError),
}

/// Stops every live or interrupted agent below a root of a session's tree, one stop per agent,
/// all at once, a helper through its provider's driver and a bridged or workflow run through the
/// interventions service's interrupt.
pub struct AgentTreeSweep {
    // The read pool the descendants and each run's version are read through.
    pool: Arc<DatabaseReadPool>,
    // The registered drivers, which stop a helper.
    providers: Arc<ProviderRegistry>,
    // The interventions service, which interrupts a bridged or workflow run.
    interventions: InterventionService,
    // The session's log, which a helper already interrupted and then stopped is told to.
    appender: Arc<SessionEventAppender>,
}

/// The outcome of stopping one child, before a sweep pairs it with its tree member.
pub enum StopAnswer {
    /// Stopped, leaving it in this state.
    Stopped(ChildStoppedState),
    /// The stop committed, but the run could not release all its resources.
    StoppedWithCleanupFailure(ChildStoppedState),
    /// It had already ended, or was found interrupted.
    AlreadyEnded,
    /// The original bridge caller lost its grant before admission.
    Canceled,
    /// No stop is outstanding and the caller can retry with a fresh read of the run.
    Retryable(String),
    /// The stop was refused, or the provider got it without confirming the result.
    Failed(String),
}

impl AgentTreeSweep {
    /// A sweep reading through `pool`, stopping helpers through `providers`' drivers and runs
    /// through `interventions`, and appending through `appender` one `agent.subagent.stopped` for
    /// each helper read interrupted that its driver then stopped for good.
    pub fn new(
        pool: Arc<DatabaseReadPool>,
        providers: Arc<ProviderRegistry>,
        interventions: InterventionService,
        appender: Arc<SessionEventAppender>,
    ) -> Self {
        Self {
            pool,
            providers,
            interventions,
            appender,
        }
    }

    /// Stops every agent below `root` in `session_id`'s tree that is live or interrupted, and,
    /// with `started_after`, queued after that sequence of the session's log, reading helper starts
    /// before `read_bound`; every stop starts at once, each bounded by its own driver's deadline,
    /// and an interrupt goes out from `actor`. Answers one outcome per agent in dispatch order,
    /// a failed stop as its own `failed` outcome. Fails only when the agents cannot be read.
    pub async fn stop_descendants(
        &self,
        session_id: SessionId,
        root: SweepRoot,
        started_after: Option<i64>,
        read_bound: i64,
        actor: InterventionActor,
    ) -> Result<Vec<ChildStopOutcome>, AgentTreeSweepError> {
        let descendants = self
            .targets(session_id, root, started_after, read_bound)
            .await?;
        Ok(self.stop_targets(session_id, descendants, actor).await)
    }

    pub(in crate::agent_tree) async fn targets(
        &self,
        session_id: SessionId,
        root: SweepRoot,
        started_after: Option<i64>,
        read_bound: i64,
    ) -> Result<Vec<Descendant>, AgentTreeSweepError> {
        self.pool
            .read(
                ReadLength::Long,
                move |reader| -> Result<_, AgentTreeSweepError> {
                    let snapshot = reader
                        .unchecked_transaction()
                        .map_err(AgentTreeReadError::from)?;
                    let targets =
                        read_descendants(&snapshot, &session_id, &root, started_after, read_bound)?;
                    snapshot.commit().map_err(AgentTreeReadError::from)?;
                    Ok(targets)
                },
            )
            .await
    }

    // Only dispatch to the exact runs that passed the caller's confirmation check.
    pub(in crate::agent_tree) async fn stop_targets(
        &self,
        session_id: SessionId,
        descendants: Vec<Descendant>,
        actor: InterventionActor,
    ) -> Vec<ChildStopOutcome> {
        join_all(
            descendants
                .into_iter()
                .map(|descendant| self.stop(session_id, descendant, &actor)),
        )
        .await
    }

    // Stops one descendant and tells how, with its member.
    async fn stop(
        &self,
        session_id: SessionId,
        descendant: Descendant,
        actor: &InterventionActor,
    ) -> ChildStopOutcome {
        let (run_id, answer) = match descendant.stop {
            DescendantStop::Helper {
                provider_name,
                carrying_run_id,
                run_id,
                subagent_id,
            } => {
                let answer = self
                    .stop_helper(session_id, &provider_name, run_id, subagent_id.clone())
                    .await;
                // A helper read interrupted keeps its run's record, so its stop for good is told
                // by an event of its own, once the driver has answered.
                let is_held_stop = descendant.state == RunState::Interrupted
                    && matches!(answer, StopAnswer::Stopped(ChildStoppedState::Stopped));
                let answer = if is_held_stop {
                    self.record_held_stop(SubagentLifecyclePayload {
                        session_id,
                        run_id: carrying_run_id,
                        provider: provider_name,
                        subagent_id,
                        child_run_id: Some(run_id),
                        parent_tool_call_id: None,
                        task: None,
                        is_launch: false,
                        source_epoch: None,
                        source_position: None,
                    })
                    .await
                } else {
                    answer
                };
                (run_id, answer)
            }
            DescendantStop::Run { run_id } => (
                run_id,
                stop_child_run(&self.pool, &self.interventions, run_id, actor, None).await,
            ),
        };
        outcome_of(descendant.member, run_id, answer)
    }

    // Appends `agent.subagent.stopped` of `stopped`, the stop answered stopped once it is kept and
    // failed when it is not.
    async fn record_held_stop(&self, stopped: SubagentLifecyclePayload) -> StopAnswer {
        let session_id = stopped.session_id;
        let draft = match SessionEventDraft::of_session(
            session_id,
            &SessionEvent::AgentSubagentStopped(stopped),
        ) {
            Ok(draft) => draft,
            Err(error) => return StopAnswer::Failed(describe_error(&error)),
        };
        match self
            .appender
            .append(draft, SessionEventLinkage::default())
            .await
        {
            Ok(_) => StopAnswer::Stopped(ChildStoppedState::Stopped),
            Err(error) => StopAnswer::Failed(describe_error(&error)),
        }
    }

    // A helper's stop by its provider's driver.
    async fn stop_helper(
        &self,
        session_id: SessionId,
        provider_name: &ProviderId,
        run_id: RunId,
        subagent_id: SubagentId,
    ) -> StopAnswer {
        let driver = match self.providers.lookup(provider_name) {
            Ok(driver) => driver,
            Err(refusal) => return StopAnswer::Failed(refusal.code.as_str().to_owned()),
        };
        let stopped = driver
            .stop_child_run(HelperStopParams {
                session_id,
                run_id,
                subagent_id,
            })
            .await;
        match stopped {
            Ok(HelperStopOutcome::Stopped) => StopAnswer::Stopped(ChildStoppedState::Stopped),
            Ok(HelperStopOutcome::Interrupted) => {
                StopAnswer::Stopped(ChildStoppedState::Interrupted)
            }
            Ok(HelperStopOutcome::AlreadyInterrupted | HelperStopOutcome::AlreadyEnded) => {
                StopAnswer::AlreadyEnded
            }
            Err(error) => StopAnswer::Failed(driver_failure_text(&error)),
        }
    }
}

/// Cancels a queued bridge or workflow run, or interrupts it if already started.
/// A stop the provider has not confirmed is never reported as successful.
pub async fn stop_child_run(
    pool: &DatabaseReadPool,
    interventions: &InterventionService,
    run_id: RunId,
    actor: &InterventionActor,
    cancel: Option<AppendCancellation>,
) -> StopAnswer {
    let mut run = match read_run_through::<RunEngineError>(pool, run_id).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            return StopAnswer::Failed(RefusalCode::AgentRunNotFound.as_str().to_owned());
        }
        Err(error) => return StopAnswer::Retryable(describe_error(&error)),
    };
    if matches!(run.state, RunState::Queued | RunState::Interrupted) {
        match interventions
            .queue
            .stop_queued_child(run_id, cancel.clone())
            .await
        {
            Ok(QueuedChildStop::Stopped) => return StopAnswer::Stopped(ChildStoppedState::Stopped),
            Ok(QueuedChildStop::StoppedWithCleanupFailure) => {
                return StopAnswer::StoppedWithCleanupFailure(ChildStoppedState::Stopped);
            }
            Ok(QueuedChildStop::Canceled) => return StopAnswer::Canceled,
            Ok(QueuedChildStop::Started) => {
                run = match read_run_through::<RunEngineError>(pool, run_id).await {
                    Ok(Some(run)) if !run.state.is_terminal() => run,
                    Ok(_) => return StopAnswer::AlreadyEnded,
                    Err(error) => return StopAnswer::Retryable(describe_error(&error)),
                };
            }
            Err(error) => return StopAnswer::Retryable(describe_error(error.as_ref())),
        }
    } else if run.state.is_terminal() {
        return StopAnswer::AlreadyEnded;
    }
    let interrupt =
        AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::ReturnToDraft {
            exchange_event_id: None,
            target_run_id: run_id,
            expected_run_version: safe_run_version(run.version),
            client_idempotency_key: mint_client_key(),
            reason: None,
            deliver_first: None,
        });
    let answer = interventions
        .apply_intervention(
            interrupt,
            actor.clone(),
            cancel.map(InterruptAdmission::Bridge),
        )
        .await
        .map(|receipt| receipt.answer);
    match answer {
        Ok(
            AgentRunInterveneResponse::Applied { .. } | AgentRunInterveneResponse::Degraded { .. },
        ) => StopAnswer::Stopped(ChildStoppedState::Interrupted),
        // The dispatch went out with no answer back, so its row stays open until the run ends.
        Ok(
            AgentRunInterveneResponse::Accepted { .. }
            | AgentRunInterveneResponse::Requested { .. },
        ) => StopAnswer::Failed(RefusalCode::ProviderTimeout.as_str().to_owned()),
        Ok(AgentRunInterveneResponse::Expired { .. }) => {
            let expired = <&'static str>::from(InterventionState::Expired);
            unapplied(pool, run_id, StopAnswer::Retryable(expired.to_owned())).await
        }
        Ok(AgentRunInterveneResponse::Rejected {
            rejection_reason, ..
        }) => {
            let refused = StopAnswer::Failed(rejection_reason.as_str().to_owned());
            unapplied(pool, run_id, refused).await
        }
        Ok(AgentRunInterveneResponse::Failed { failure_reason, .. }) => {
            StopAnswer::Retryable(failure_reason.as_str().to_owned())
        }
        Err(InterventionError::Append(SessionEventAppendError::Append(
            EventAppendError::Canceled,
        ))) => StopAnswer::Canceled,
        Err(error) => StopAnswer::Failed(describe_error(&error)),
    }
}

// An interrupt that applied nothing counts as already ended if the run ended meanwhile.
async fn unapplied(pool: &DatabaseReadPool, run_id: RunId, answer: StopAnswer) -> StopAnswer {
    match read_run_through::<RunEngineError>(pool, run_id).await {
        Ok(Some(run)) if run.state.is_terminal() => StopAnswer::AlreadyEnded,
        Ok(_) => answer,
        Err(error) => StopAnswer::Retryable(describe_error(&error)),
    }
}

// The outcome `answer` tells for `child`, with only a public cause leaving the service.
fn outcome_of(child: AgentTreeMember, child_run_id: RunId, answer: StopAnswer) -> ChildStopOutcome {
    match answer {
        StopAnswer::Stopped(state) | StopAnswer::StoppedWithCleanupFailure(state) => {
            ChildStopOutcome::Stopped {
                child,
                child_run_id: None,
                state,
                reason: None,
            }
        }
        StopAnswer::AlreadyEnded => ChildStopOutcome::AlreadyEnded {
            child,
            child_run_id: None,
            state: None,
            reason: None,
        },
        StopAnswer::Canceled => ChildStopOutcome::Failed {
            child,
            child_run_id,
            state: None,
            reason: stop_failure_reason(RefusalCode::RequestCanceled.as_str()),
        },
        StopAnswer::Failed(text) | StopAnswer::Retryable(text) => ChildStopOutcome::Failed {
            child,
            child_run_id,
            state: None,
            reason: stop_failure_reason(&text),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests;
