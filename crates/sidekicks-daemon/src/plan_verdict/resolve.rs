//! The person's verdict on a plan, resolved: every verdict passes one entry, which answers a plan
//! already settled at once, then takes the plan's lock and reads it again, and refuses a planning
//! session that is gone. A closed session may still hand off a plan. Keep answers the planning
//! session's driver and settles the plan `open` in one guarded write; a settle the guard refuses
//! answers the state the plan now holds. Build answers the driver and settles the plan `accepted`
//! through the build arm, which stores mode Build and, for a plan holding no request, queues the
//! build message with the settle. Fresh records the hand-off before starting its steps.

use std::sync::Arc;

use serde_json::json;
use sidekicks_artifact::plans::service::PlanError;
use sidekicks_artifact::plans::verdict::{
    PlanSettleOutcome, PlanSettleVerdict, PlanVerdicts, StoredPlan,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plan::{
    PlanHandOffStep, PlanHandOffUnfinishedDetails, PlanId, PlanPendingResponse,
    PlanResolveResponse, PlanState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_queue::error::QueueError;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::errors::ProviderSessionError;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::changes::refuse_unchangeable_session;
use sidekicks_session::create::SessionCreateError;
use sidekicks_session::driver_resolution::{LiveRunDriverError, read_session_provider};
use sidekicks_session::run::agent::RunAgentReadError;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::session_directory::read_session_state_through;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;

use crate::plan_verdict::build::{HeldBuild, PlanBuild};
use crate::plan_verdict::owner::PlanningDriver;

mod fresh;

/// Resolves the person's verdicts on plans through the planning session's driver and the plan's
/// guarded settle.
pub(crate) struct PlanResolution {
    verdicts: Arc<PlanVerdicts>,
    reads: Arc<DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
    read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
}

/// Why a verdict was not resolved: a refusal with its code, or a fault of the store, the driver or
/// a stored row.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PlanResolveError {
    /// A refusal with its code.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The plan's read or settle failed.
    #[error(transparent)]
    Plan(#[from] PlanError),
    /// The proposing run has no readable agent or admitted payer.
    #[error(transparent)]
    Owner(#[from] RunAgentReadError),
    /// The process that submitted a held plan could not be resolved.
    #[error(transparent)]
    Binding(#[from] LiveRunDriverError),
    /// The planning session's driver did not take the verdict; nothing was written.
    #[error("the provider's driver did not take the plan's verdict")]
    Driver(#[from] DriverError),
    /// A fresh session was refused before the plan changed hands.
    #[error(transparent)]
    Creation(#[from] SessionCreateError),
    /// A build could not confirm the session's permissions or record its mode.
    #[error(transparent)]
    ProviderSession(#[from] ProviderSessionError),
    /// The run queue failed a build message's send with a fault; a refusal reads `Refused`.
    #[error(transparent)]
    Queue(QueueError),
    /// The driver answered a build of a plan holding no request with no message to send.
    #[error("the provider's driver gave plan {plan_id}'s build no message")]
    FollowUpMissing {
        /// The plan.
        plan_id: PlanId,
    },
    /// The driver's message for a build is one a message refuses.
    #[error("the provider's driver gave a build a message that cannot be sent")]
    FollowUpInvalid(#[source] TextError),
    /// A read of the session did not reach a connection.
    #[error(transparent)]
    Read(#[from] DatabaseReadError),
    /// SQLite refused a read of the session, or a stored column does not read as its type.
    #[error("a read of the planning session failed")]
    Database(#[from] rusqlite::Error),
    /// The plan's row holds a state no answer carries: handed off with no fresh session, or still
    /// waiting after a settle the guard refused.
    #[error("plan {plan_id}'s stored state cannot be answered")]
    StoredStateInvalid {
        /// The plan.
        plan_id: PlanId,
    },
}

// A plan the entry let through: settled already, so answered as it stands, or waiting under its
// lock.
enum HeldPlan<'lock> {
    Settled(PlanResolveResponse),
    Waiting {
        hold: KeyHold<'lock, PlanId>,
        plan: StoredPlan,
    },
}

impl PlanResolution {
    /// Resolution settling through `verdicts`, reading sessions through `reads` up to where
    /// `read_damaged_from_sequence` says each log stops being readable, and reaching each planning
    /// session's driver in `providers`.
    pub(crate) fn new(
        verdicts: Arc<PlanVerdicts>,
        reads: Arc<DatabaseReadPool>,
        providers: Arc<ProviderRegistry>,
        read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    ) -> Self {
        Self {
            verdicts,
            reads,
            providers,
            read_damaged_from_sequence,
        }
    }

    /// Reads the waiting plan and the failures the person can retry, including older log pages.
    pub(crate) async fn pending(
        &self,
        session_id: SessionId,
    ) -> Result<PlanPendingResponse, PlanResolveError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                PlanVerdicts::pending(reader, &session_id)?.ok_or_else(|| {
                    sidekicks_ipc::not_found::session::session_not_found(&session_id).into()
                })
            })
            .await
    }

    /// Answers a held request and settles open. A lost race returns the recorded verdict.
    pub(crate) async fn keep(
        &self,
        session_id: SessionId,
        plan_id: PlanId,
        device_id: DeviceId,
    ) -> Result<PlanResolveResponse, PlanResolveError> {
        let (hold, plan) = match self.hold_waiting(session_id, plan_id, false).await? {
            HeldPlan::Settled(answer) => return Ok(answer),
            HeldPlan::Waiting { hold, plan } => (hold, plan),
        };
        let owner = PlanningDriver::read(
            &plan,
            &self.reads,
            &self.providers,
            self.read_damaged_from_sequence.as_ref(),
        )
        .await?;
        match owner
            .driver
            .answer_plan(AnswerPlanParams {
                session_id: plan.session_id,
                plan_id,
                holds_request: plan.holds_request,
                verdict: PlanVerdict::Keep {},
            })
            .await?
        {
            // A request answered or withdrawn meanwhile leaves the plan to the guarded settle,
            // which reads back whatever settled it.
            PlanVerdictAnswer::Answered { .. } | PlanVerdictAnswer::NotHeld {} => {}
        }
        let outcome = self
            .verdicts
            .settle(
                &hold,
                plan.session_id,
                PlanSettleVerdict::Keep,
                device_id,
                Vec::new(),
            )
            .await?;
        answer_settle(plan_id, outcome, PlanResolveResponse::Open { plan_id })
    }

    /// Builds on the process holding the request, or starts a lead turn at the checked
    /// session level. A refused follow-up restores Plan mode.
    pub(crate) async fn build(
        &self,
        session_id: SessionId,
        plan_id: PlanId,
        device_id: DeviceId,
        sessions: &ProviderSessions,
        queue: &RunQueue,
    ) -> Result<PlanResolveResponse, PlanResolveError> {
        let (hold, plan) = match self.hold_waiting(session_id, plan_id, false).await? {
            HeldPlan::Settled(answer) => return Ok(answer),
            HeldPlan::Waiting { hold, plan } => (hold, plan),
        };
        let read_owner = || {
            PlanningDriver::read(
                &plan,
                &self.reads,
                &self.providers,
                self.read_damaged_from_sequence.as_ref(),
            )
        };
        // Only a lead build moves the session's mode. Resolve an unheld plan's lead
        // under the transition, and verify a held lead still uses its original driver.
        let (owner, permission) = if plan.holds_request {
            let owner = read_owner().await?;
            let permission = if let Some(agent) = owner.independent {
                HeldBuild::Agent(agent)
            } else {
                let permission = sessions.hold_build(session_id).await?;
                let current = read_session_provider::<PlanResolveError>(
                    &self.reads,
                    self.read_damaged_from_sequence.as_ref(),
                    session_id,
                )
                .await?;
                if current.is_none_or(|(provider, _)| provider != owner.provider) {
                    return Err(session_process_unavailable(session_id).into());
                }
                HeldBuild::Lead(permission)
            };
            (owner, permission)
        } else {
            let permission = sessions.hold_build(session_id).await?;
            (read_owner().await?, HeldBuild::Lead(permission))
        };
        let build = PlanBuild {
            verdicts: &self.verdicts,
            sessions,
            driver: owner.driver.as_ref(),
            hold: &hold,
            plan: &plan,
            device_id,
        };
        let outcome = match permission {
            HeldBuild::Lead(permission) if !plan.holds_request => {
                build.build_holding_no_request(permission, queue).await?
            }
            held => build.build_held(held).await?,
        };
        answer_settle(plan_id, outcome, PlanResolveResponse::Accepted { plan_id })
    }

    // The entry: a settled plan answers at once, with no wait for its lock; a waiting one is read
    // again under the lock, then its planning session must still take a change.
    async fn hold_waiting(
        &self,
        session_id: SessionId,
        plan_id: PlanId,
        is_fresh: bool,
    ) -> Result<HeldPlan<'_>, PlanResolveError> {
        let before_lock = self
            .verdicts
            .read_plan(plan_id)
            .await?
            .filter(|plan| plan.session_id == session_id)
            .ok_or_else(|| plan_not_found(plan_id))?;
        if let Some(answer) = settled_answer(plan_id, &before_lock)? {
            return Ok(HeldPlan::Settled(answer));
        }
        let hold = self.verdicts.plan_lock().acquire(plan_id).await;
        let plan = self
            .verdicts
            .read_plan(plan_id)
            .await?
            .filter(|plan| plan.session_id == session_id)
            .ok_or_else(|| plan_not_found(plan_id))?;
        if let Some(answer) = settled_answer(plan_id, &plan)? {
            return Ok(HeldPlan::Settled(answer));
        }
        match read_session_state_through::<PlanResolveError>(&self.reads, plan.session_id).await? {
            None | Some(SessionState::PurgeRequested) => return Err(plan_not_found(plan_id).into()),
            Some(
                state @ (SessionState::Provisioning
                | SessionState::Active
                | SessionState::Archived
                | SessionState::Closed),
            ) => {
                if !is_fresh {
                    refuse_unchangeable_session(&plan.session_id, state)?;
                }
            }
        }
        Ok(HeldPlan::Waiting { hold, plan })
    }
}

// What a verdict's settle answers: `settled` once written, else the state the plan now holds.
fn answer_settle(
    plan_id: PlanId,
    outcome: PlanSettleOutcome,
    settled: PlanResolveResponse,
) -> Result<PlanResolveResponse, PlanResolveError> {
    match outcome {
        PlanSettleOutcome::Settled => Ok(settled),
        PlanSettleOutcome::Unchanged(stored) => settled_answer(plan_id, &stored)?
            .ok_or(PlanResolveError::StoredStateInvalid { plan_id }),
        PlanSettleOutcome::Gone => Err(plan_not_found(plan_id).into()),
    }
}

// The answer a settled plan gives, `None` while it waits. Fails for a handed-off row that names
// no fresh session.
fn settled_answer(
    plan_id: PlanId,
    stored: &StoredPlan,
) -> Result<Option<PlanResolveResponse>, PlanResolveError> {
    Ok(match stored.state {
        PlanState::Waiting => None,
        PlanState::Accepted => Some(PlanResolveResponse::Accepted { plan_id }),
        PlanState::HandedOff => Some(PlanResolveResponse::HandedOff {
            plan_id,
            fresh_session_id: stored
                .fresh_session_id
                .ok_or(PlanResolveError::StoredStateInvalid { plan_id })?,
        }),
        PlanState::Open => Some(PlanResolveResponse::Open { plan_id }),
    })
}

/// Refuses an operation that needs a hand-off to finish first.
pub(crate) fn hand_off_unfinished(
    fresh_session_id: SessionId,
    step: PlanHandOffStep,
) -> DomainError {
    DomainError::new(
        "The plan hand-off did not finish.",
        RefusalCode::PlanHandOffUnfinished,
    )
    .with_detail(PlanHandOffUnfinishedDetails {
        fresh_session_id,
        step,
    })
}

// `plan.notFound` for a plan no row holds, or whose planning session is gone or being purged.
fn plan_not_found(plan_id: PlanId) -> DomainError {
    DomainError::new("This daemon holds no such plan", RefusalCode::PlanNotFound)
        .with_detail(json!({ "planId": plan_id }))
}

#[cfg(test)]
pub(super) mod tests;
