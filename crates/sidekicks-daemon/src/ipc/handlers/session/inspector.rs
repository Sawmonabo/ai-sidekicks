//! Session memory and hooks over the provider session's transition lock.

use std::sync::Arc;

use futures::FutureExt;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryUpdate, SessionHookList, SessionMemoryRead,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_queue::provider_session::auto_memory::SessionInspector;

/// Registers the inspector methods. A duplicate fails the daemon's start.
pub(crate) fn register_session_inspector(
    registry: &mut MethodRegistryBuilder,
    inspector: Arc<SessionInspector>,
) -> Result<(), RegistrationError> {
    let memory = Arc::clone(&inspector);
    registry.register::<SessionMemoryRead, _>(move |request, _context: HandlerContext| {
        let memory = Arc::clone(&memory);
        async move { Ok(memory.read_memory(request.session_id).await?) }.boxed()
    })?;
    let hooks = Arc::clone(&inspector);
    registry.register::<SessionHookList, _>(move |request, _context: HandlerContext| {
        let hooks = Arc::clone(&hooks);
        async move { Ok(hooks.list_hooks(request.session_id).await?) }.boxed()
    })?;
    registry.register::<SessionAutoMemoryUpdate, _>(move |request, context: HandlerContext| {
        let inspector = Arc::clone(&inspector);
        async move {
            Ok(inspector
                .change_auto_memory(request, context.cancellation)
                .await?)
        }
        .boxed()
    })
}
