//! Private socket lifetime, caller admission and the native listener's connection budget.

use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_ipc::caller_process::descent::CallerCheck;
use sidekicks_ipc::protocol_negotiation::{CallerAdmission, CallerAdmissionCheck};
use sidekicks_platforms::{
    DaemonRunFolder, LocalSocketListener, LocalSocketListenerExt as _, LocalSocketStream,
    PinnedProcess, ProcessRecord, RUN_FOLDER_FILE_MODE, read_socket_path_entry,
};
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_std::file::atomic_write::{write_and_flush, write_file_atomically};
use tempfile::TempDir;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{Bridge, Caller, wsl};
use crate::daemon::run_folder::clear_left_socket;
use crate::ipc::local_gateway::GuestGateway;

/// The HTTP listener owns its published address.
pub(super) struct Socket {
    listener: Mutex<LocalSocketListener>,
    address_file: PathBuf,
    _short_folder: Option<TempDir>,
}

/// The same caller check guards HTTP and RPC in a distribution.
pub(super) struct Callers {
    reader: Arc<dyn CallerProcessReader>,
    admit: CallerAdmissionCheck,
}

/// Serves the native socket and the guest streams until the daemon ends its work.
pub(crate) async fn serve(
    bridge: Arc<Bridge>,
    folder: &DaemonRunFolder,
    reader: Arc<dyn CallerProcessReader>,
    check: &Arc<CallerCheck>,
    token: &str,
    gateway: GuestGateway,
    stop: CancellationToken,
) -> AbortOnDropHandle<()> {
    let token = Arc::new(BearerToken::kept(token).expect("the start minted a session token"));
    let callers = Callers::new(reader, check);
    if let Err(error) = publish_program(folder.clone()).await {
        tracing::error!(
            error = &error as &(dyn Error + 'static),
            "the Windows CLI path could not be published"
        );
    }
    let socket = Socket::bind(folder).await;
    AbortOnDropHandle::new(tokio::spawn(async move {
        let guests = wsl::follow(Arc::clone(&bridge), gateway);
        let native = async {
            match socket {
                Ok(socket) => callers.serve_native(socket, bridge, token).await,
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "the terminal bridge could not bind"
                    );
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            () = stop.cancelled() => {}
            () = guests => {}
            () = native => {}
        }
    }))
}

// RPC already owns the private run folder. Keep the launcher after stop, even if
// HTTP cannot bind, so the distribution can start or uninstall the Windows service.
async fn publish_program(folder: DaemonRunFolder) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        if let Some((file, program)) = folder.bridge_program()? {
            write_and_flush(&file, program.as_bytes(), RUN_FOLDER_FILE_MODE)
                .map_err(io::Error::other)?;
        }
        Ok(())
    })
    .await?
}

impl Socket {
    /// Publishes the address only after the listener owns it.
    pub(super) async fn bind(folder: &DaemonRunFolder) -> io::Result<Self> {
        let (address, short_folder) = folder.bridge_address()?;
        let entry = read_socket_path_entry(&address)?;
        clear_left_socket(&address, entry)
            .await
            .map_err(io::Error::other)?;
        let listener = DaemonRunFolder::bind_bridge(&address)?;
        let address_file = folder.folder_path.join("bridge.address");
        let text = address.into_os_string().into_string().map_err(|path| {
            io::Error::other(format!(
                "the terminal socket address is not text: {}",
                PathBuf::from(path).display()
            ))
        })?;
        write_file_atomically(&address_file, text, RUN_FOLDER_FILE_MODE)
            .await
            .map_err(io::Error::other)?;
        Ok(Self {
            listener: Mutex::new(listener),
            address_file,
            _short_folder: short_folder,
        })
    }

    /// Race only the accepts. Once a socket is taken, its caller check must finish.
    pub(super) async fn accept(&self) -> io::Result<LocalSocketStream> {
        self.listener.lock().await.accept().await
    }
}

impl Callers {
    /// Use the same reader for the pinned peer and its ancestry.
    pub(super) fn new(reader: Arc<dyn CallerProcessReader>, check: &Arc<CallerCheck>) -> Self {
        Self {
            reader,
            admit: check.admission_check(),
        }
    }

    /// Pin the local caller before accepting any bytes. A missing peer can only be refused.
    pub(super) async fn pin(
        &self,
        stream: LocalSocketStream,
    ) -> io::Result<(LocalSocketStream, Option<PinnedProcess>)> {
        let (stream, peer) = self.reader.read_peer_process(stream).await?;
        match peer {
            Ok(process) => Ok((stream, process)),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the local caller could not be pinned"
                );
                Ok((stream, None))
            }
        }
    }

    /// Neither HTTP nor a guest socket can claim the signed desktop exception.
    pub(super) async fn admission(&self, process: Option<&PinnedProcess>) -> CallerAdmission {
        let Some(process) = process else {
            return CallerAdmission::Refused;
        };
        (self.admit)(process.clone(), false)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "the local caller could not be verified"
                );
                CallerAdmission::Refused
            })
    }

    /// A refused connection has no identity, so HTTP can answer without dispatching.
    pub(super) async fn identify(
        &self,
        stream: LocalSocketStream,
    ) -> io::Result<(LocalSocketStream, Option<ProcessRecord>)> {
        let (stream, process) = self.pin(stream).await?;
        let Some(process) = process else {
            return Ok((stream, None));
        };
        // A provider hook's exceptional admission is only for its dedicated IPC methods.
        if self.admission(Some(&process)).await != CallerAdmission::TokenRequired {
            return Ok((stream, None));
        }
        let record = tokio::task::spawn_blocking(move || process.record()).await??;
        Ok((stream, record))
    }

    async fn serve_native(self, socket: Socket, bridge: Arc<Bridge>, token: Arc<BearerToken>) {
        let mut calls = JoinSet::new();
        loop {
            let accept = async {
                let stream = socket.accept().await?;
                timeout(Duration::from_secs(5), self.identify(stream)).await?
            };
            match accept_with_capacity(&mut calls, accept).await {
                Ok((stream, record)) => {
                    let caller = record.map(|process| Caller {
                        process,
                        place: None,
                    });
                    calls.spawn(Arc::clone(&bridge).connection(stream, caller, Arc::clone(&token)));
                }
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a terminal connection could not be accepted"
                    );
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}

/// Reap completed requests without dropping a connection during its caller check.
pub(super) async fn accept_with_capacity<T>(
    calls: &mut JoinSet<()>,
    accept: impl Future<Output = T>,
) -> T {
    tokio::pin!(accept);
    loop {
        tokio::select! {
            Some(done) = calls.join_next(), if !calls.is_empty() => {
                if let Err(error) = done {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "a terminal request ended early"
                    );
                }
            }
            accepted = &mut accept, if calls.len() < MAX_CALLS_IN_FLIGHT => return accepted,
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.address_file)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the terminal address could not be removed"
            );
        }
    }
}
