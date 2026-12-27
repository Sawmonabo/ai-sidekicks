//! Where a driver reads the prompts a session's tool servers offer for its `/` list, and follows
//! them as they change: the daemon's tool-server client answers it once it runs.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandEntry,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;

use crate::driver::mcp_server::status::McpServerStatusProducer;

/// One conversation's prompt routes. A replacement can reuse the registration
/// while opening new routes through a different producer.
pub struct PromptRegistration {
    /// The live registration at the start of the read.
    pub id: RuntimeBindingId,
    /// The exact producer that supplied the routes.
    pub producer: McpServerStatusProducer,
}

/// The daemon's tool-server client's side of the `/` list: each working server's prompts for a
/// session, registered through a `PortRegistration`. Until it is registered, the list holds no
/// tool-server prompt.
pub trait ServerPromptPort: Send + Sync {
    /// Each working tool server's prompts for the session, as prompt entries naming a server and
    /// carrying the title it gives a prompt. The picker and a writer both name their
    /// original conversation so a parallel process cannot publish on their behalf.
    fn read_prompts(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        registration: PromptRegistration,
    ) -> BoxFuture<'_, Vec<ProviderCommandEntry>>;

    /// Calls `on_change` when a server's prompts for the session change, until the returned
    /// call stops the watch.
    fn watch_prompts(
        &self,
        session_id: SessionId,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Box<dyn FnOnce() + Send>;
}
