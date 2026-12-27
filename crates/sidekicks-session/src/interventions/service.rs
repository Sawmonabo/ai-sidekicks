//! The one path every intervention takes: record it, accept it against the run, dispatch it once
//! and record its outcome. Each step is one write carrying its row's move, its guards and its
//! `agent.intervention.*` event, so a crash leaves the row at the last step that committed, and
//! every decision read from the run is checked again by a guarded statement inside the write it
//! decides.
//!
//! A person's request whose run moved before its accept expires undispatched, and once dispatched
//! the driver's verdict is recorded whatever the run did meanwhile. A person's `Send now`, an
//! interrupt that puts a waiting message first in the next turn, hands that message ahead of what
//! the provider holds instead where the provider reads a priority message, and records no row: the
//! message carries the request's key. An interrupt holds the run queue's hands to its run from
//! before its accept until it settles, and its applied or degraded verdict is written with the
//! run's end; a retry's verdict advances the run's version. A dispatch that throws ends the request
//! `failed`; one the provider got with no answer back leaves its row `accepted`, and an interrupt's
//! queue hold held, until the run's end or a turn's end settles both, and a row such a settle
//! reached while its dispatch was out answers that outcome. Retries on one run take turns under a
//! per-run lock, and interrupts, the daemon's own at a limit and for an undo among them, under
//! another, so a stop never waits behind a retry and a retry still queued when it lands meets the
//! advanced version and expires.

use std::sync::Arc;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::{
    PROVIDER_FAILURE_DETAIL_MAX_LEN, PROVIDER_FALLBACK_ACTION_MAX_LEN,
};
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::run::events::{InterventionActor, RunStateChangeState};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, AgentRunInterveneResponse, InterruptScope, InterventionId,
    InterventionType,
};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::bound_failure_detail;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{SessionEventAppendError, SessionEventLinkage};

use self::errors::{DispatchError, failure_text_of};
use self::reached_state::{ReachedState, draft};
use self::request::{
    interrupt_choice_of, interrupt_keys, intervention_type_of, request_guards, stored_payload_of,
};
use self::saved::with_failed_read;
use self::send_now::release_choice;
use crate::interventions::interrupt_queue::{
    InterruptCause, InterruptChoice, InterruptEnd, InterruptQueue, SendNowOrder,
};
use crate::interventions::store::{
    InterventionTransition, RequestedIntervention, UnresolvedInterventionState,
    insert_requested_intervention_statement, move_intervention_statement,
    record_unreleased_statement, run_at_scope_statement, run_in_states_statement,
};
use crate::run::engine::RunEngine;
use crate::run::engine::errors::RunEngineError;
use crate::run::projection::advance_run_version_statement;
use crate::run::read::{RunRead, read_run_through};
use crate::run::refusals::RunRefusal;
use crate::run::state_change::RunWriteCompanions;
use crate::run::transitions::states_that_may_enter;

mod dispatch;
pub(crate) mod errors;
pub(super) mod reached_state;
mod request;
mod restart_hand;
mod saved;
mod send_now;
#[cfg(any(test, feature = "test-support"))]
pub mod test_fixture;
pub use self::errors::InterventionError;

/// Distinct cached reads for an intervention by id or reused key, a send-now request by
/// run and key, and the scoped interrupt guard. The run and provider reads count toward
/// the run pause's capacity, the queue item toward the run queue's, and pending interrupts
/// toward the run engine's.
pub const INTERVENTION_SERVICE_STATEMENT_CAPACITY: usize = 4;

// The positions of the accepting write's two guards and its row's move among its statements.
const ACCEPT_VERSION_GUARD_INDEX: usize = 0;
const ACCEPT_STATE_GUARD_INDEX: usize = 1;
const ACCEPT_MOVE_INDEX: usize = 2;

/// What the interventions service reads and writes through.
pub struct InterventionServiceDeps {
    /// The read pool every read borrows a connection from.
    pub pool: Arc<DatabaseReadPool>,
    /// The run engine, which routes an interrupt and forgets a limit's hand no stop awaits.
    pub engine: Arc<RunEngine>,
    /// The registered drivers, which carry out a dispatch.
    pub providers: Arc<ProviderRegistry>,
    /// The run queue, which an interrupt's end goes through.
    pub queue: Arc<dyn InterruptQueue>,
}

/// Takes every intervention on a run, a person's from their device's connection and the daemon's
/// own at a limit and for an undo, to one durable row, at most one dispatch and one outcome.
/// Cloning shares its locks, so a clone a task carries orders its writes with the rest.
#[derive(Clone)]
pub struct InterventionService {
    /// The read pool every read borrows a connection from.
    pub(super) pool: Arc<DatabaseReadPool>,
    /// The run engine.
    pub(super) engine: Arc<RunEngine>,
    /// The registered drivers.
    pub(super) providers: Arc<ProviderRegistry>,
    /// The run queue.
    pub(crate) queue: Arc<dyn InterruptQueue>,
    /// Orders each run's interrupts, a person's and the daemon's own alike, and each retry's read
    /// of the run's spent `Send now` keys through the record of its row.
    pub(super) interrupt_lock: Arc<KeyedLock<RunId>>,
    // Orders each run's retries; a retry takes it before the interrupt lock.
    retry_lock: Arc<KeyedLock<RunId>>,
}

/// What one intervention's writes and events name.
#[derive(Clone, Debug)]
pub(super) struct InterventionTarget {
    /// The run's session.
    pub(super) session_id: SessionId,
    /// The intervention.
    pub(super) intervention_id: InterventionId,
    /// The run it acts on.
    pub(super) target_run_id: RunId,
    /// What it does.
    pub(super) intervention_type: InterventionType,
    /// Who it is from.
    pub(super) actor: InterventionActor,
}

/// What carrying out an intervention did, with the waiting messages an interrupt took back from
/// the provider, which none of it runs.
pub(super) enum Verdict {
    /// The retry started a turn on the new model.
    Retried(Box<RunWriteCompanions>),
    /// Carried out as asked.
    Applied {
        /// The messages taken back.
        canceled: Vec<QueueItemId>,
    },
    /// Carried out through the fallback the driver names, where it named one.
    Degraded {
        /// The fallback taken.
        fallback_action: Option<FreeFormText<PROVIDER_FALLBACK_ACTION_MAX_LEN>>,
        /// The messages taken back.
        canceled: Vec<QueueItemId>,
    },
}

// An outcome that applies nothing.
enum Resolution {
    // Refused, with why.
    Rejected(FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>),
    // Outdated before it could apply.
    Expired,
}

// What a person's dispatch produced, as the row's next move from `accepted`.
enum DispatchOutcome {
    Carried(Verdict),
    Unapplied(Resolution),
}

// What accepting and dispatching a person's recorded request came to.
enum Dispatched {
    // The accept's guards refused it, with the outcome that ends the row from `requested`.
    Unaccepted(Resolution),
    // The dispatch answered.
    Answered(DispatchOutcome),
    // The dispatch threw.
    Threw(DispatchError),
    // The provider got it with no answer back.
    Unanswered,
    // A turn's end settled the row before the accept could move it.
    SettledSince,
}

/// A row's move as written, or none where the row reached an outcome since it was read: its run's
/// end or a turn's end settled it, and let go a person's interrupt's queue hold with it.
pub(super) enum RowMove<T> {
    /// The move landed, with what it recorded.
    Made(T),
    /// Another write settled the row first.
    SettledSince,
}

/// A dispatch's failure as the row's `failed` outcome records it, with what the dispatch threw.
pub(super) enum RecordedFailure {
    /// The row ended `failed` with this reason, which its event and the answer carry.
    Recorded {
        /// The reason recorded.
        reason: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
        /// What the dispatch threw.
        dispatch: DispatchError,
    },
    /// The row reached an outcome another write gave it before the failure could be recorded.
    SettledSince {
        /// What the dispatch threw.
        dispatch: DispatchError,
    },
}

// Who lets go a person's interrupt's run queue hold: the request, once its own write settled the
// row or it failed, or the run engine, whose settle of the row at the run's end or a turn's end
// lets it go.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HoldRelease {
    ByRequest,
    BySettle,
}

/// The turn selected for an ordinary interrupt. A tool also needs its original
/// caller and starting message until the write that accepts the stop.
pub enum InterruptAdmission {
    /// A lead or a peer selected by session controls.
    Selected(InterruptScope),
    /// An agent stopped a bridged run by id and version. Only its acceptance is durable.
    Bridge(AppendCancellation),
    /// A message sender's explicit stop. Only the scope is durable.
    Tool {
        /// The target turn seen before waiting.
        scope: InterruptScope,
        /// The live tool and message authority.
        cancel: AppendCancellation,
    },
}

/// A saved answer can never authorize a new stop on the other end of an exchange.
#[derive(Debug)]
pub struct InterventionReceipt {
    /// The wire answer, including on retries and priority deliveries.
    pub answer: AgentRunInterveneResponse,
    /// The first caller's authority to finish an interrupt, issued only after confirmation.
    pub applied_interrupt: Option<InterventionId>,
}

impl InterventionReceipt {
    fn answer_only(answer: AgentRunInterveneResponse) -> Self {
        Self {
            answer,
            applied_interrupt: None,
        }
    }
}

// A recorded request's answer, with who lets go its interrupt's queue hold.
struct Applied {
    answer: Result<AgentRunInterveneResponse, InterventionError>,
    hold_release: HoldRelease,
}

/// What an interrupt's verdict ends its run with.
pub(super) struct RunEndOfVerdict {
    /// The run version the interrupt was accepted at.
    pub(super) accepted_run_version: i64,
    /// Whose interrupt it is.
    pub(super) cause: InterruptCause,
}

impl Applied {
    // A failure before any settle could reach the row's hold.
    fn failed(error: InterventionError) -> Self {
        Self {
            answer: Err(error),
            hold_release: HoldRelease::ByRequest,
        }
    }
}

impl InterventionService {
    /// A service over `deps`, with no run locked.
    pub fn new(deps: InterventionServiceDeps) -> Self {
        let InterventionServiceDeps {
            pool,
            engine,
            providers,
            queue,
        } = deps;
        Self {
            pool,
            engine,
            providers,
            queue,
            interrupt_lock: Arc::new(KeyedLock::new()),
            retry_lock: Arc::new(KeyedLock::new()),
        }
    }

    /// Records `request` from `actor`, accepts it if the run is still at its expected version and
    /// in a state its type acts on, dispatches it once and answers with the state it reached. A
    /// reused key answers the saved result. A marked priority message whose earlier hand dropped
    /// may be handed again under the same key. Refuses `agent.run.notFound`
    /// for an unknown run and `agent.intervention.idempotencyConflict` for a reused key whose
    /// request differs; a dispatch that throws answers `failed` with its reason, and one the
    /// provider got with no answer back answers `accepted`, its row and an interrupt's queue hold
    /// left for the run's end or a turn's end to settle, or the outcome such a settle gave it.
    /// A daemon-selected interrupt keeps its observed turn and any exchange scope on restart.
    pub async fn apply_intervention(
        &self,
        request: AgentRunInterveneRequest,
        actor: InterventionActor,
        admission: Option<InterruptAdmission>,
    ) -> Result<InterventionReceipt, InterventionError> {
        let (scope, cancel) = match admission {
            None => (None, None),
            Some(InterruptAdmission::Selected(scope)) => (Some(scope), None),
            Some(InterruptAdmission::Bridge(cancel)) => (None, Some(cancel)),
            Some(InterruptAdmission::Tool { scope, cancel }) => (Some(scope), Some(cancel)),
        };
        let (run_id, lock) = match &request {
            AgentRunInterveneRequest::Interrupt(interrupt) => {
                (interrupt_keys(interrupt).0, &self.interrupt_lock)
            }
            AgentRunInterveneRequest::FasterModelRetry { target_run_id, .. } => {
                (*target_run_id, &self.retry_lock)
            }
        };
        let _hold = lock.acquire(run_id).await;
        // A `Send now` records its key under the interrupt lock, so a retry reads the key and
        // records its own row under that lock too, and two requests under one key never both run;
        // the retry lets it go before its dispatch.
        let sent_now_hold = match &request {
            AgentRunInterveneRequest::Interrupt(_) => None,
            AgentRunInterveneRequest::FasterModelRetry { .. } => {
                Some(self.interrupt_lock.acquire(run_id).await)
            }
        };
        let run = self.require_run(run_id).await?;
        // A reused key answers what it saved before any queue hold is taken: a saved row's replay
        // redoes none of the queue's work, and a `Send now`'s replay goes to the queue only while
        // its message waits. Read under the locks, it never sees a request in flight.
        let (expected_run_version, key) = request_guards(&request);
        if let Some(answer) = self.answer_sent_now(&request, run_id, &run, key).await? {
            return Ok(InterventionReceipt::answer_only(answer));
        }
        if let Some(saved) = self.read_saved_intervention(run_id, key).await? {
            return self
                .answer_saved(&request, run_id, saved)
                .await
                .map(InterventionReceipt::answer_only);
        }
        let target = InterventionTarget {
            session_id: run.session_id,
            intervention_id: mint_intervention_id(),
            target_run_id: run_id,
            intervention_type: intervention_type_of(&request),
            actor,
        };
        let requested = RequestedIntervention {
            intervention_id: target.intervention_id,
            target_run_id: run_id,
            intervention_type: target.intervention_type,
            payload: stored_payload_of(&request, scope.as_ref()),
            expected_run_version,
            client_idempotency_key: key.clone(),
            device_id: device_of(&target.actor),
        };
        let AgentRunInterveneRequest::Interrupt(interrupt) = &request else {
            self.record(&target, &requested).await?;
            drop(sent_now_hold);
            return self
                .accept_and_apply(&target, &request, None, None)
                .await
                .answer
                .map(InterventionReceipt::answer_only);
        };
        if let Some(answer) = self.send_now(interrupt, &target).await? {
            return Ok(InterventionReceipt::answer_only(answer));
        }
        // The queue's hold comes before the row, so a hold that fails leaves no row to apply.
        let choice = interrupt_choice_of(interrupt);
        if !self
            .queue
            .hold_for_interrupt(run_id, target.intervention_id, choice, cancel.clone())
            .await
            .map_err(InterventionError::Queue)?
        {
            return Err(SessionEventAppendError::Append(EventAppendError::Canceled).into());
        }
        // A tool's request alone cannot authorize a restart. Record it in the acceptance
        // write, after waiting out a queue hand, so withdrawal leaves no replayable row.
        let applied = if let Some(cancel) = cancel {
            self.accept_and_apply(&target, &request, scope, Some((requested, cancel)))
                .await
        } else {
            match self.record(&target, &requested).await {
                Ok(()) => self.accept_and_apply(&target, &request, scope, None).await,
                Err(error) => Applied::failed(error),
            }
        };
        let answer = self
            .release_unless_settled(&target, choice, applied)
            .await?;
        let applied_interrupt = matches!(
            answer,
            AgentRunInterveneResponse::Applied { .. } | AgentRunInterveneResponse::Degraded { .. }
        )
        .then_some(target.intervention_id);
        Ok(InterventionReceipt {
            answer,
            applied_interrupt,
        })
    }

    // Answers `applied`, first letting go the run queue's hold the interrupt took with `choice`
    // unless a settle lets it go; both are tried, their failures kept together.
    async fn release_unless_settled(
        &self,
        target: &InterventionTarget,
        choice: InterruptChoice,
        applied: Applied,
    ) -> Result<AgentRunInterveneResponse, InterventionError> {
        let Applied {
            answer,
            hold_release,
        } = applied;
        if hold_release == HoldRelease::BySettle {
            return answer;
        }
        let choice = release_choice(choice, answer.as_ref().ok());
        let released = self
            .queue
            .release_interrupt(target.target_run_id, target.intervention_id, choice)
            .await
            .map_err(InterventionError::Queue);
        match settle_all(
            (answer, released),
            "applying an interrupt and releasing its hold",
        ) {
            Ok((answer, ())) => Ok(answer),
            Err(SettleFailures::One(failure)) => Err(failure),
            Err(many @ SettleFailures::Many { .. }) => {
                Err(InterventionError::Several(Box::new(many)))
            }
        }
    }

    // Accepts the recorded request against the run, dispatches it once and records its outcome.
    async fn accept_and_apply(
        &self,
        target: &InterventionTarget,
        request: &AgentRunInterveneRequest,
        scope: Option<InterruptScope>,
        pending: Option<(RequestedIntervention, AppendCancellation)>,
    ) -> Applied {
        let unrecorded = pending.is_some();
        match self
            .accept_and_dispatch(target, request, scope, pending)
            .await
        {
            // A stale tool stop wrote nothing, so there is no requested row to expire.
            Ok(Dispatched::Unaccepted(_)) if unrecorded => Applied {
                answer: self.answer(target, &ReachedState::Expired).await,
                hold_release: HoldRelease::ByRequest,
            },
            Ok(dispatched) => self.settle_dispatched(target, request, dispatched).await,
            Err(error) => Applied::failed(error),
        }
    }

    // Records what the dispatch of the accepted request came to as its row's outcome.
    async fn settle_dispatched(
        &self,
        target: &InterventionTarget,
        request: &AgentRunInterveneRequest,
        dispatched: Dispatched,
    ) -> Applied {
        let interrupt_accepted = target.intervention_type == InterventionType::Interrupt
            && !matches!(dispatched, Dispatched::Unaccepted(_));
        let row_move = match dispatched {
            // The provider may still carry it out, so the row and the hold stay for the run's end
            // or a turn's end, the run's end settling it here when it read the row too early.
            Dispatched::Unanswered => {
                let answer = match self
                    .engine
                    .settle_unresolved_of_ended_run(target.target_run_id)
                    .await
                {
                    Ok(_) => self.answer_stored(target).await,
                    Err(error) => Err(error.into()),
                };
                return Applied {
                    answer,
                    hold_release: HoldRelease::BySettle,
                };
            }
            Dispatched::SettledSince => Ok(RowMove::SettledSince),
            Dispatched::Unaccepted(resolution) => {
                self.resolve(target, UnresolvedInterventionState::Requested, resolution)
                    .await
            }
            Dispatched::Answered(DispatchOutcome::Unapplied(resolution)) => {
                self.resolve(target, UnresolvedInterventionState::Accepted, resolution)
                    .await
            }
            Dispatched::Answered(DispatchOutcome::Carried(verdict)) => {
                let end = match request {
                    AgentRunInterveneRequest::Interrupt(interrupt) => Some(RunEndOfVerdict {
                        accepted_run_version: i64::from(request_guards(request).0),
                        cause: InterruptCause::Person(interrupt_choice_of(interrupt)),
                    }),
                    AgentRunInterveneRequest::FasterModelRetry { .. } => None,
                };
                self.record_verdict(target, verdict, end).await
            }
            Dispatched::Threw(dispatch) => match self.record_failure(target, dispatch).await {
                Ok(RecordedFailure::Recorded { reason, .. }) => {
                    Ok(RowMove::Made(ReachedState::Failed(reason)))
                }
                Ok(RecordedFailure::SettledSince { .. }) => Ok(RowMove::SettledSince),
                Err(error) => Err(error),
            },
        };
        match row_move {
            Ok(RowMove::Made(state)) => Applied {
                answer: self.answer(target, &state).await,
                hold_release: HoldRelease::ByRequest,
            },
            Ok(RowMove::SettledSince) => Applied {
                answer: self.answer_stored(target).await,
                hold_release: HoldRelease::BySettle,
            },
            Err(error) if interrupt_accepted => {
                // An acceptance can still be in force after its verdict write failed.
                // The ending path owns any durable queue choice. Never dispatch again.
                if let Err(settle) = self
                    .engine
                    .settle_unresolved_of_ended_run(target.target_run_id)
                    .await
                {
                    tracing::error!(
                        intervention_id = %target.intervention_id,
                        error = &settle as &(dyn std::error::Error + 'static),
                        "settling an interrupt after its verdict write failed"
                    );
                }
                let hold_release = match self.read_settled(target).await {
                    Ok(true) => HoldRelease::ByRequest,
                    Ok(false) => HoldRelease::BySettle,
                    Err(read) => {
                        return Applied {
                            answer: Err(saved::with_failed_read(error, read)),
                            hold_release: HoldRelease::BySettle,
                        };
                    }
                };
                Applied {
                    answer: Err(error),
                    hold_release,
                }
            }
            Err(error) => Applied::failed(error),
        }
    }

    // Accepts the recorded request against the run and dispatches it once.
    async fn accept_and_dispatch(
        &self,
        target: &InterventionTarget,
        request: &AgentRunInterveneRequest,
        scope: Option<InterruptScope>,
        pending: Option<(RequestedIntervention, AppendCancellation)>,
    ) -> Result<Dispatched, InterventionError> {
        let (expected_run_version, _key) = request_guards(request);
        let rejected = |code: RefusalCode| {
            Ok(Dispatched::Unaccepted(Resolution::Rejected(
                FreeFormText::new(code.as_str().to_owned())
                    .expect("a refusal code is a machine-readable cause"),
            )))
        };
        let reorders_waiting = match self.reserve_send_now(target, request).await {
            Ok(SendNowOrder::First) => false,
            Ok(SendNowOrder::Reorder) => true,
            Ok(SendNowOrder::Expired) => return Ok(Dispatched::Unaccepted(Resolution::Expired)),
            Ok(SendNowOrder::Refused(refusal)) => return rejected(refusal.code),
            Err(error) => {
                tracing::error!(
                    intervention_id = %target.intervention_id,
                    error = &*error as &(dyn std::error::Error + 'static),
                    "reserving a message for Send now failed"
                );
                return rejected(RefusalCode::AgentQueueItemChangeRefused);
            }
        };
        let accepting_states = match target.intervention_type {
            InterventionType::Interrupt => states_that_may_enter(RunStateChangeState::Interrupted),
            InterventionType::FasterModelRetry => vec![RunState::Running],
        };
        let mut linkage = SessionEventLinkage {
            transactional_prelude: vec![
                run_at_scope_statement(
                    &target.target_run_id,
                    i64::from(expected_run_version),
                    scope.as_ref(),
                ),
                run_in_states_statement(&target.target_run_id, &accepting_states),
            ],
            ..SessionEventLinkage::default()
        };
        let unrecorded = pending.is_some();
        if let Some((requested, cancel)) = pending {
            linkage.cancel_before_queue = Some(cancel);
            linkage
                .preceding_events
                .push(draft(target, &ReachedState::Requested)?);
            linkage
                .transactional_prelude
                .push(insert_requested_intervention_statement(&requested));
        }
        linkage
            .transactional_prelude
            .push(move_intervention_statement(
                &target.intervention_id,
                &InterventionTransition::Accept,
            ));
        let accepted = self
            .engine
            .appender
            .append(draft(target, &ReachedState::Accepted)?, linkage)
            .await;
        if let Err(error) = accepted {
            return match error.refused_statement_index() {
                Some(ACCEPT_VERSION_GUARD_INDEX) => Ok(Dispatched::Unaccepted(Resolution::Expired)),
                Some(ACCEPT_STATE_GUARD_INDEX) => rejected(RefusalCode::AgentRunInvalidTransition),
                Some(ACCEPT_MOVE_INDEX) if !unrecorded => Ok(Dispatched::SettledSince),
                _ => Err(error.into()),
            };
        }
        Ok(self
            .dispatch_once(target, request, reorders_waiting, scope)
            .await)
    }

    /// Records an applied or degraded verdict from `accepted`: an interrupt's in the write that
    /// ends its run through the run queue as `end` says, handing it the messages the provider gave
    /// back, and alone where the run ended since; a retry's with the run's version advanced.
    /// Answers the state reached, or none where the run's end or a turn's end settled the row
    /// first. Fails as the run queue or the write fails.
    pub(super) async fn record_verdict(
        &self,
        target: &InterventionTarget,
        verdict: Verdict,
        end: Option<RunEndOfVerdict>,
    ) -> Result<RowMove<ReachedState>, InterventionError> {
        let mut model_change = None;
        let (transition, state, canceled) = match verdict {
            Verdict::Retried(change) => {
                model_change = Some(change);
                (
                    InterventionTransition::Apply {
                        from: UnresolvedInterventionState::Accepted,
                    },
                    ReachedState::Applied,
                    Vec::new(),
                )
            }
            Verdict::Degraded {
                fallback_action,
                canceled,
            } => (
                InterventionTransition::Degrade { fallback_action },
                ReachedState::Degraded,
                canceled,
            ),
            Verdict::Applied { canceled } => (
                InterventionTransition::Apply {
                    from: UnresolvedInterventionState::Accepted,
                },
                ReachedState::Applied,
                canceled,
            ),
        };
        let row_move = move_intervention_statement(&target.intervention_id, &transition);
        let event = draft(target, &state)?;
        let late_choice = end.as_ref().and_then(|end| match end.cause {
            InterruptCause::Person(choice) => Some(choice),
            InterruptCause::Limit { .. } | InterruptCause::Undo => None,
        });
        let has_ended_run = match end {
            Some(RunEndOfVerdict {
                accepted_run_version,
                cause,
            }) => self
                .queue
                .end_run_for_interrupt(InterruptEnd {
                    run_id: target.target_run_id,
                    accepted_run_version,
                    cause,
                    canceled,
                    verdict: RunWriteCompanions {
                        statements: vec![row_move.clone()],
                        preceding_events: vec![event.clone()],
                        settled_interventions: vec![target.intervention_id],
                        ..RunWriteCompanions::default()
                    },
                })
                .await
                .map_err(InterventionError::Queue)?,
            None => false,
        };
        if !has_ended_run {
            // An interrupt's verdict never advances the version, having found its run ended. Any
            // other verdict stands whatever the run did since the accept, so its advance holds no
            // comparand.
            let statements = match target.intervention_type {
                InterventionType::Interrupt => {
                    let mut statements = Vec::new();
                    if let Some(choice) = late_choice.filter(|choice| choice.changes_queue()) {
                        statements
                            .push(record_unreleased_statement(&target.intervention_id, choice));
                    }
                    statements.push(row_move);
                    statements
                }
                InterventionType::FasterModelRetry => vec![
                    advance_run_version_statement(&target.session_id, &target.target_run_id),
                    row_move,
                ],
            };
            let row_move_index = statements.len() - 1;
            if let Some(change) = model_change {
                let mut guarded = statements.clone();
                guarded.extend(change.statements);
                let guard_end = guarded.len();
                match self
                    .engine
                    .append(event.clone(), guarded, change.preceding_events, None)
                    .await
                {
                    Ok(_) => return Ok(RowMove::Made(state)),
                    // A newer model or payer wins. Record only the dispatch outcome.
                    Err(error)
                        if error
                            .refused_statement_index()
                            .is_some_and(|index| index > row_move_index && index < guard_end) => {}
                    Err(error) if error.refused_statement_index() == Some(row_move_index) => {
                        return self.settled_since_or(target, error.into()).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if let Err(error) = self
                .engine
                .append(event, statements, Vec::new(), None)
                .await
            {
                return match error.refused_statement_index() {
                    Some(index) if index == row_move_index => {
                        self.settled_since_or(target, error.into()).await
                    }
                    _ => Err(error.into()),
                };
            }
        }
        Ok(RowMove::Made(state))
    }

    /// Ends the row `failed` from `accepted` with what `dispatch` threw, its event and the row
    /// carrying one reason, unless the run's end or a turn's end settled the row first. Fails with
    /// [`InterventionError::Unrecorded`], keeping both causes, when the write does not land.
    pub(super) async fn record_failure(
        &self,
        target: &InterventionTarget,
        dispatch: DispatchError,
    ) -> Result<RecordedFailure, InterventionError> {
        let reason = bound_failure_detail(
            &failure_text_of(&dispatch, target.intervention_type),
            FreeFormText::new("The intervention's dispatch failed without a message".to_owned())
                .expect("the fallback is non-blank and within the cap"),
        );
        let state = ReachedState::Failed(reason.clone());
        let recorded = self
            .engine
            .append(
                draft(target, &state)?,
                vec![move_intervention_statement(
                    &target.intervention_id,
                    &InterventionTransition::Fail {
                        reason: reason.clone(),
                    },
                )],
                Vec::new(),
                None,
            )
            .await;
        let Err(record) = recorded else {
            return Ok(RecordedFailure::Recorded { reason, dispatch });
        };
        // The row's move is the write's one statement.
        let is_settled_since = if record.refused_statement_index() == Some(0) {
            self.is_settled_since(target).await
        } else {
            Ok(false)
        };
        let unrecorded = |dispatch, record| InterventionError::Unrecorded {
            intervention_id: target.intervention_id,
            dispatch: Box::new(dispatch),
            record,
        };
        match is_settled_since {
            Ok(true) => Ok(RecordedFailure::SettledSince { dispatch }),
            Ok(false) => Err(unrecorded(dispatch, record)),
            Err(read) => Err(with_failed_read(unrecorded(dispatch, record), read)),
        }
    }

    // Ends the row from `from` in an outcome that applies nothing, with its event, unless the run's
    // end or a turn's end settled it first.
    async fn resolve(
        &self,
        target: &InterventionTarget,
        from: UnresolvedInterventionState,
        resolution: Resolution,
    ) -> Result<RowMove<ReachedState>, InterventionError> {
        let (transition, state) = match resolution {
            Resolution::Rejected(reason) => (
                InterventionTransition::Reject {
                    from,
                    reason: reason.clone(),
                },
                ReachedState::Rejected(reason),
            ),
            Resolution::Expired => (
                InterventionTransition::Expire { from },
                ReachedState::Expired,
            ),
        };
        let resolved = self
            .engine
            .append(
                draft(target, &state)?,
                vec![move_intervention_statement(
                    &target.intervention_id,
                    &transition,
                )],
                Vec::new(),
                None,
            )
            .await;
        match resolved {
            Ok(_) => Ok(RowMove::Made(state)),
            // The row's move is the write's one statement.
            Err(error) if error.refused_statement_index() == Some(0) => {
                self.settled_since_or(target, error.into()).await
            }
            Err(error) => Err(error.into()),
        }
    }

    /// The run as it reads now, refused `agent.run.notFound` for a run the daemon has no row for.
    /// Fails as the read fails.
    pub(super) async fn require_run(&self, run_id: RunId) -> Result<RunRead, RunEngineError> {
        read_run_through::<RunEngineError>(&self.pool, run_id)
            .await?
            .ok_or(RunEngineError::Refused(RunRefusal::NotFound { run_id }))
    }
}

/// A fresh intervention id.
pub(super) fn mint_intervention_id() -> InterventionId {
    InterventionId::new(&mint_uuid_v7().to_string()).expect("a minted UUID is an intervention id")
}

// The stored device of a request from `actor`: none for the daemon's own.
fn device_of(actor: &InterventionActor) -> Option<DeviceId> {
    match actor {
        InterventionActor::Daemon(_) => None,
        InterventionActor::Device(device) => Some(device.device_id().clone()),
    }
}

#[cfg(test)]
pub(crate) mod tests;
