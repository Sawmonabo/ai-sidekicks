//! A person's controls on a session's helpers: one helper's interrupt and its pause or continue,
//! named by its handle, and the stop of every agent the session dispatched; the interrupt and the
//! stop record the device the call came from as their actor.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method::Method as _;
use sidekicks_contracts::orchestration::{AgentChildRunLinkList, AgentRunCreate};
use sidekicks_contracts::run::children::{
    AgentChildRunStopAllResponse, ChildStopFailure, SessionInterruptOutcome, stop_failure_reason,
};
use sidekicks_contracts::run::control::{
    AgentChildRunInterrupt, AgentChildRunPausedUpdate, AgentChildRunStopAll,
};
use sidekicks_contracts::run::events::InterventionActor;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_queue::service::AgentRunStart;
use sidekicks_session::agent_tree::controls::ChildRunControls;
use sidekicks_session::agent_tree::read::read_agent_tree;
use sidekicks_session::budget::spend::read_session_spend;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::calling_person;
use super::queue::RunQueueMethods;

/// Registers `agent.childRun.interrupt`, `agent.childRun.paused.update` and
/// `agent.childRun.stopAll` over `controls`. Fails the start when one is already registered.
pub(crate) fn register_child_run_controls(
    registry: &mut MethodRegistryBuilder,
    controls: Arc<ChildRunControls>,
    methods: &RunQueueMethods,
) -> Result<(), RegistrationError> {
    let pool = Arc::clone(&methods.pool);
    let damaged = Arc::clone(&methods.read_damaged_from_sequence);
    registry.register::<AgentChildRunLinkList, _>(move |request, _context: HandlerContext| {
        let pool = Arc::clone(&pool);
        let session_id = request.session_id;
        let bound = session_read_bound(&*damaged, &session_id, None);
        async move {
            let tree = pool
                .read(ReadLength::Long, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    if !session_exists(&snapshot, &session_id)? {
                        return Ok::<_, Box<dyn Error + Send + Sync>>(None);
                    }
                    let spend = read_session_spend(&snapshot, &session_id)?;
                    let tree = read_agent_tree(&snapshot, &session_id, bound, &spend.agent_spend)?;
                    snapshot.commit()?;
                    Ok(Some(tree))
                })
                .await
                .map_err(HandlerError::Internal)?;
            Ok(tree.ok_or_else(|| session_not_found(&session_id))?)
        }
        .boxed()
    })?;
    let queue = Arc::clone(&methods.queue);
    registry.register::<AgentRunCreate, _>(move |request, context: HandlerContext| {
        let queue = Arc::clone(&queue);
        async move {
            let device_id = context.calling_device(AgentRunCreate::DESCRIPTOR.method)?;
            Ok(queue
                .create_agent_run(AgentRunStart::Device { request, device_id })
                .await?)
        }
        .boxed()
    })?;
    let interrupts = Arc::clone(&controls);
    registry.register::<AgentChildRunInterrupt, _>(move |request, context: HandlerContext| {
        let controls = Arc::clone(&interrupts);
        async move {
            let actor = calling_person(&context, AgentChildRunInterrupt::DESCRIPTOR.method)?;
            Ok(controls
                .interrupt(request, InterventionActor::Device(actor))
                .await?)
        }
        .boxed()
    })?;
    let pauses = Arc::clone(&controls);
    registry.register::<AgentChildRunPausedUpdate, _>(
        move |request, _context: HandlerContext| {
            let controls = Arc::clone(&pauses);
            async move { Ok(controls.paused_update(request).await?) }.boxed()
        },
    )?;
    let messages = Arc::clone(&methods.messages);
    registry.register::<AgentChildRunStopAll, _>(move |request, context: HandlerContext| {
        let controls = Arc::clone(&controls);
        let messages = Arc::clone(&messages);
        async move {
            let actor = calling_person(&context, AgentChildRunStopAll::DESCRIPTOR.method)?;
            let actor = InterventionActor::Device(actor);
            let session = request.session_id;
            let everything = request.interrupt_everything;
            let sessions = async {
                if everything {
                    messages.interrupt_everything(session, actor.clone()).await
                } else {
                    Ok(Vec::new())
                }
            };
            let (stopped, sessions) =
                tokio::join!(controls.stop_all(request, actor.clone()), sessions);
            let mut result = match stopped {
                Ok(result) => result,
                Err(error) if !everything || sessions.is_err() => return Err(error.into()),
                Err(error) => {
                    tracing::error!(%error, "Could not stop the session's children");
                    AgentChildRunStopAllResponse {
                        children: Vec::new(),
                        children_failure: Some(ChildStopFailure::Unavailable),
                        sessions: Vec::new(),
                    }
                }
            };
            result.sessions = sessions.unwrap_or_else(|error| {
                tracing::error!(%error, "Could not interrupt the session and its peers");
                vec![SessionInterruptOutcome {
                    session_id: session,
                    failure: Some(stop_failure_reason("")),
                }]
            });
            Ok(result)
        }
        .boxed()
    })
}
