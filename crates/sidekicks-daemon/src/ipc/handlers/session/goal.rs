//! `session.goal.update` and `session.goal.clear`, which set or clear the goal of a session's
//! lead agent through its provider, outside every undo's and compaction's hold on the session's
//! lead, since the provider may run the goal as a turn of the lead's.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::session::goal::{
    SessionGoalClear, SessionGoalClearRequest, SessionGoalUpdate, SessionGoalUpdateRequest,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_queue::service::RunQueue;

use crate::orchestration::goal_service::SessionGoals;

/// Registers `session.goal.update` and `session.goal.clear` over `goals`, which refuses as its
/// doc names, each run through `queue` once no hold on the session's lead stands. Fails the start
/// when a method is already registered.
pub(crate) fn register_session_goal_methods(
    registry: &mut MethodRegistryBuilder,
    goals: Arc<SessionGoals>,
    queue: Arc<RunQueue>,
) -> Result<(), RegistrationError> {
    let updating = Arc::clone(&goals);
    let update_queue = Arc::clone(&queue);
    registry.register::<SessionGoalUpdate, _>(
        move |request: SessionGoalUpdateRequest, _context: HandlerContext| {
            let goals = Arc::clone(&updating);
            let queue = Arc::clone(&update_queue);
            async move {
                let session_id = request.session_id;
                Ok(queue
                    .run_with_lead_free(session_id, goals.update(request))
                    .await??)
            }
            .boxed()
        },
    )?;
    registry.register::<SessionGoalClear, _>(
        move |request: SessionGoalClearRequest, _context: HandlerContext| {
            let goals = Arc::clone(&goals);
            let queue = Arc::clone(&queue);
            async move {
                let session_id = request.session_id;
                Ok(queue
                    .run_with_lead_free(session_id, goals.clear(request))
                    .await??)
            }
            .boxed()
        },
    )
}
