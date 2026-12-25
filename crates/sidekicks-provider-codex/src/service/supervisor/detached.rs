//! Connections that serve work outside a live session, including account
//! reads and recovery of conversations on a previous service.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CodexAppServerConnection, CodexConnectionEvents, CodexConnectionHandlers, open_codex_connection,
};
use crate::transport::socket::{CodexSocketWait, dial_service};
use crate::version::CODEX_CLIENT_NAME;

impl CodexService {
    /// Opens a second connection on the running service that belongs to no session, for a read
    /// that must not touch one, such as the capability probe, or a conversation of the driver's
    /// own, such as a title's; its notifications and close go to `events`. Fails as a start or a
    /// dial fails.
    pub(crate) async fn open_detached_connection(
        &self,
        events: Arc<dyn CodexConnectionEvents>,
    ) -> Result<CodexAppServerConnection, CodexError> {
        self.ensure_started(self.dependencies.startup_timeout)
            .await?;
        let socket = self.physical_socket();
        self.dial_detached_connection(
            socket.as_deref().unwrap_or(self.socket_path()),
            events,
            self.dependencies.startup_timeout,
        )
        .await
    }

    /// Dials a connection that belongs to no session on whatever listens at `socket`, with no
    /// start, its handshake answered within `bound`; its notifications and close go to `events`.
    /// Fails as the dial or the handshake fails.
    pub(crate) async fn dial_detached_connection(
        &self,
        socket: &Path,
        events: Arc<dyn CodexConnectionEvents>,
        bound: Duration,
    ) -> Result<CodexAppServerConnection, CodexError> {
        let (sender, receiver) = dial_service(
            socket,
            CodexSocketWait::Never,
            &self.dependencies,
            &CancellationToken::new(),
        )
        .await?;
        let (connection, _reply) = open_codex_connection(
            sender,
            receiver,
            self.detached_connection_handlers(events),
            CODEX_CLIENT_NAME,
            bound,
        )
        .await?;
        Ok(connection)
    }

    /// The handlers of a connection on the service that belongs to no session: its notifications
    /// and close to `events`, no ask routed, and the switching service's token refreshes answered
    /// as on its main connection, since Codex sends one to every connection and takes the first
    /// answer.
    pub(crate) fn detached_connection_handlers(
        &self,
        events: Arc<dyn CodexConnectionEvents>,
    ) -> CodexConnectionHandlers {
        CodexConnectionHandlers {
            events,
            responder: None,
            token_refresher: self.token_refresher(),
            raw_messages: Arc::clone(&self.dependencies.raw_messages),
        }
    }
}
