//! Connections that serve work outside a live session, including account
//! reads and recovery of conversations on a previous service.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::ProcessRecord;
use sidekicks_provider::driver::contract::params_and_results::DriverCliVersionReport;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{CodexService, LiveService};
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

    /// Opens a connection outside any session. Its notifications and close go to `events`.
    /// Fails if the service cannot start, changes or cannot be reached.
    pub(crate) async fn open_detached_connection(
        &self,
        events: Arc<dyn CodexConnectionEvents>,
    ) -> Result<CodexAppServerConnection, CodexError> {
        let (connection, _) = self.open_detached_with_version(events).await?;
        Ok(connection)
    }

    /// Opens a detached connection with its own handshake report paired with the primary's
    /// executable path when available. Fails if the service cannot start, changes or cannot
    /// be reached.
    pub(crate) async fn open_detached_with_version(
        &self,
        events: Arc<dyn CodexConnectionEvents>,
    ) -> Result<
        (
            CodexAppServerConnection,
            Option<SpawnedProviderVersionReading>,
        ),
        CodexError,
    > {
        self.ensure_started(self.dependencies.startup_timeout)
            .await?;
        let primary = self.connection()?;
        let (target, disconnected) = primary.additional_dial().ok_or_else(service_disconnected)?;
        let socket = self.physical_socket();
        let check_primary = |live: &LiveService| {
            if primary.is_closed()
                || live
                    .connection
                    .as_ref()
                    .is_none_or(|current| !Arc::ptr_eq(current, &primary))
            {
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
                check_primary(&self.lock_live())?;
                Ok(handlers)
            },
        );
        tokio::select! {
            biased;
            () = disconnected.cancelled() => Err(service_disconnected()),
            result = dial => {
                let (connection, report) = result?;
                let live = self.lock_live();
                check_primary(&live)?;
                let version = live.version.as_ref().map(|build| {
                    SpawnedProviderVersionReading::new(&build.resolved_executable_path, report)
                });
                Ok((connection, version))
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
        let (connection, _) = self
            .dial_with_handlers(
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
            .await?;
        Ok(connection)
    }

    async fn dial_with_handlers(
        &self,
        socket: &Path,
        target: CodexDial,
        cancel: &CancellationToken,
        bound: Duration,
        handlers: impl FnOnce() -> Result<CodexConnectionHandlers, CodexError>,
    ) -> Result<(CodexAppServerConnection, DriverCliVersionReport), CodexError> {
        let deadline = Instant::now() + bound;
        let (sender, receiver) = dial_service(socket, target, &self.dependencies, cancel).await?;
        let (mut connection, report) = open_codex_connection(
            sender,
            receiver,
            handlers()?,
            CODEX_CLIENT_NAME,
            deadline.saturating_duration_since(Instant::now()),
        )
        .await?;
        connection.files = self.personal_files().as_ref().map(Arc::downgrade);
        if connection.is_closed() {
            return Err(service_disconnected());
        }
        Ok((connection, report))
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
