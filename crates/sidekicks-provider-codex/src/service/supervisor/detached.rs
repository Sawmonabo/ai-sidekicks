//! Connections that serve work outside a live session, including account
//! reads and recovery of conversations on a previous service.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::ProcessRecord;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::CodexService;
use crate::service::process::CodexListener;
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CodexAppServerConnection, CodexConnectionEvents, CodexConnectionHandlers, open_codex_connection,
};
use crate::transport::socket::{CodexDial, dial_service};
use crate::version::CODEX_CLIENT_NAME;

impl CodexService {
    /// The live connection and its published process, read together so recovery
    /// cannot pair an old process record with a replacement's connection.
    pub(crate) fn lasting_connection(
        &self,
    ) -> Option<(ProcessRecord, Arc<CodexAppServerConnection>)> {
        let live = self.lock_live();
        let connection = live.connection.as_ref()?;
        let process = self.lasting_process()?;
        (live.process.as_ref()?.process_id == process.id() && !connection.is_closed())
            .then(|| (process, Arc::clone(connection)))
    }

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
        let primary = self.connection()?;
        let (target, disconnected) = primary.additional_dial().ok_or_else(service_disconnected)?;
        let socket = self.physical_socket();
        let check_primary = || {
            if primary.is_closed() || !Arc::ptr_eq(&self.connection()?, &primary) {
                return Err(CodexError::Transport {
                    detail: "The Codex service changed during the connection.".to_owned(),
                    cause: None,
                });
            }
            Ok(())
        };
        let dial = self.dial_with_handlers(
            socket.as_deref().unwrap_or(self.socket_path()),
            target,
            &disconnected,
            self.dependencies.startup_timeout,
            || {
                // The reader can receive a refresh during initialization. Check
                // the primary after capturing its ticket and before starting it.
                let handlers = self.detached_connection_handlers(events);
                check_primary()?;
                Ok(handlers)
            },
        );
        tokio::select! {
            biased;
            () = disconnected.cancelled() => Err(service_disconnected()),
            result = dial => {
                let connection = result?;
                check_primary()?;
                Ok(connection)
            }
        }
    }

    /// Joins the pinned listener of a kept record without starting a service.
    /// Fails if the peer changed or the handshake fails.
    pub(crate) async fn dial_detached_connection(
        &self,
        socket: &Path,
        listener: CodexListener,
        events: Arc<dyn CodexConnectionEvents>,
        bound: Duration,
    ) -> Result<CodexAppServerConnection, CodexError> {
        // A kept record may name an older process with a different payer.
        self.dial_with_handlers(
            socket,
            CodexDial::Rejoin(listener),
            &CancellationToken::new(),
            bound,
            || {
                Ok(CodexConnectionHandlers {
                    events,
                    responder: None,
                    token_refresher: None,
                    raw_messages: Arc::clone(&self.dependencies.raw_messages),
                })
            },
        )
        .await
    }

    async fn dial_with_handlers(
        &self,
        socket: &Path,
        target: CodexDial,
        cancel: &CancellationToken,
        bound: Duration,
        handlers: impl FnOnce() -> Result<CodexConnectionHandlers, CodexError>,
    ) -> Result<CodexAppServerConnection, CodexError> {
        let deadline = Instant::now() + bound;
        let (sender, receiver) = dial_service(socket, target, &self.dependencies, cancel).await?;
        let (connection, _reply) = open_codex_connection(
            sender,
            receiver,
            handlers()?,
            CODEX_CLIENT_NAME,
            deadline.saturating_duration_since(Instant::now()),
        )
        .await?;
        if connection.is_closed() {
            return Err(service_disconnected());
        }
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

fn service_disconnected() -> CodexError {
    CodexError::Transport {
        detail: "The Codex service disconnected.".to_owned(),
        cause: None,
    }
}
