//! Goal commands are always addressed to one agent's own provider conversation.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::session::goal::{
    SessionGoalClear, SessionGoalClearRequest, SessionGoalCommand, SessionGoalControlRequest,
    SessionGoalUpdate, SessionGoalUpdateRequest,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_queue::provider_session::ProviderSessions;

use crate::orchestration::goal_service::SessionGoals;

/// Registers native goal commands. Fails at startup if a method is already registered.
pub(crate) fn register_session_goal_methods(
    registry: &mut MethodRegistryBuilder,
    goals: Arc<SessionGoals>,
    sessions: Arc<ProviderSessions>,
) -> Result<(), RegistrationError> {
    let updating = Arc::clone(&goals);
    registry.register::<SessionGoalUpdate, _>(
        move |request: SessionGoalUpdateRequest, _context: HandlerContext| {
            let goals = Arc::clone(&updating);
            async move { Ok(goals.update(request).await?) }.boxed()
        },
    )?;
    let clearing = Arc::clone(&goals);
    registry.register::<SessionGoalClear, _>(
        move |request: SessionGoalClearRequest, _context: HandlerContext| {
            let goals = Arc::clone(&clearing);
            async move { Ok(goals.clear(request).await?) }.boxed()
        },
    )?;
    registry.register::<SessionGoalCommand, _>(
        move |request: SessionGoalControlRequest, _context: HandlerContext| {
            let goals = Arc::clone(&goals);
            let sessions = Arc::clone(&sessions);
            async move { Ok(goals.control(request, &sessions).await?) }.boxed()
        },
    )
}
