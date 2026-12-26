//! Pending plan cards and verdicts from the calling device.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_artifact::plans::service::PlanError;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::plan::{PlanPending, PlanResolve, PlanResolveRequest};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_queue::error::driver_failure_answer;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::service::RunQueue;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::SessionEventAppendError;

use crate::plan_verdict::hand_off::PlanHandOff;
use crate::plan_verdict::resolve::{PlanResolution, PlanResolveError};

/// Registers the plan card read and all three verdicts. A duplicate method fails startup.
pub(crate) fn register(
    registry: &mut MethodRegistryBuilder,
    resolution: Arc<PlanResolution>,
    sessions: Arc<ProviderSessions>,
    queue: Arc<RunQueue>,
    hand_off: Arc<PlanHandOff>,
) -> Result<(), RegistrationError> {
    let pending = Arc::clone(&resolution);
    registry.register::<PlanPending, _>(move |request, _context: HandlerContext| {
        let pending = Arc::clone(&pending);
        async move { Ok(pending.pending(request.session_id).await?) }.boxed()
    })?;
    registry.register::<PlanResolve, _>(move |request, context: HandlerContext| {
        let resolution = Arc::clone(&resolution);
        let sessions = Arc::clone(&sessions);
        let queue = Arc::clone(&queue);
        let hand_off = Arc::clone(&hand_off);
        async move {
            let device_id = context.calling_device(PlanResolve::DESCRIPTOR.method)?;
            let outcome = match request {
                PlanResolveRequest::Keep {
                    session_id,
                    plan_id,
                } => resolution.keep(session_id, plan_id, device_id).await,
                PlanResolveRequest::Build {
                    session_id,
                    plan_id,
                } => {
                    resolution
                        .build(session_id, plan_id, device_id, &sessions, &queue)
                        .await
                }
                PlanResolveRequest::Fresh {
                    session_id,
                    plan_id,
                    fresh,
                } => {
                    resolution
                        .fresh(session_id, plan_id, fresh, device_id, &hand_off)
                        .await
                }
            };
            outcome.map_err(HandlerError::from)
        }
        .boxed()
    })?;
    Ok(())
}

impl From<PlanResolveError> for HandlerError {
    fn from(error: PlanResolveError) -> Self {
        match error {
            PlanResolveError::Refused(refusal) => Self::Refused(refusal),
            PlanResolveError::Driver(error) => driver_failure_answer(error),
            PlanResolveError::Binding(error) => error.into(),
            PlanResolveError::Creation(error) => error.into(),
            PlanResolveError::ProviderSession(error) => error.into(),
            PlanResolveError::Queue(error) => error.into(),
            PlanResolveError::Plan(PlanError::Append(SessionEventAppendError::Append(
                EventAppendError::SessionWriteRefused(refusal),
            ))) => Self::Refused(refusal.into()),
            fault @ (PlanResolveError::Plan(_)
            | PlanResolveError::Owner(_)
            | PlanResolveError::Read(_)
            | PlanResolveError::Database(_)
            | PlanResolveError::FollowUpMissing { .. }
            | PlanResolveError::FollowUpInvalid(_)
            | PlanResolveError::StoredStateInvalid { .. }) => Self::Internal(Box::new(fault)),
        }
    }
}
