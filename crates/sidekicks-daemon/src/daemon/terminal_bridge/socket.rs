//! Private socket lifetime, caller admission and the native listener's connection budget.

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
    ProcessRecord, RUN_FOLDER_FILE_MODE, Spawner, read_socket_path_entry,
};
use sidekicks_provider::bearer_token::BearerToken;
use sidekicks_std::file::atomic_write::write_file_atomically;
use tempfile::TempDir;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{Bridge, Caller, wsl};
use crate::daemon::run_folder::clear_left_socket;

/// The caller check and the socket it guards. The same admission runs on both sides of WSL.
pub(super) struct Socket {
    listener: Mutex<LocalSocketListener>,
    reader: Arc<dyn CallerProcessReader>,
    admit: CallerAdmissionCheck,
    address_file: PathBuf,
    program_file: Option<PathBuf>,
    _short_folder: Option<TempDir>,
}

/// Serves the native socket and the guest streams until the daemon ends its work.
pub(crate) async fn serve(
    bridge: Arc<Bridge>,
    folder: &DaemonRunFolder,
    reader: Arc<dyn CallerProcessReader>,
    check: &Arc<CallerCheck>,
    token: &str,
    spawner: Spawner,
    stop: CancellationToken,
) -> AbortOnDropHandle<()> {
    let token = Arc::new(BearerToken::kept(token).expect("the start minted a session token"));
    let socket = Socket::bind(folder, reader, check).await;
    AbortOnDropHandle::new(tokio::spawn(async move {
        let guests = wsl::follow(Arc::clone(&bridge), spawner);
        let native = async {
            match socket {
                Ok(socket) => socket.serve_native(bridge, token).await,
                Err(error) => {
                    tracing::error!(%error, "the terminal bridge could not bind");
                    std::future::pending().await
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

impl Socket {
    /// Publishes the address only after the listener owns it.
    pub(super) async fn bind(
        folder: &DaemonRunFolder,
        reader: Arc<dyn CallerProcessReader>,
        check: &Arc<CallerCheck>,
    ) -> io::Result<Self> {
        let (address, short_folder) = folder.bridge_address()?;
        let entry = read_socket_path_entry(&address)?;
        clear_left_socket(&address, entry)
            .await
            .map_err(io::Error::other)?;
        let listener = DaemonRunFolder::bind_bridge(&address)?;
        let program_file = match folder.bridge_program()? {
            Some((file, program)) => {
                write_file_atomically(&file, program, RUN_FOLDER_FILE_MODE)
                    .await
                    .map_err(io::Error::other)?;
                Some(file)
            }
            None => None,
        };
        let address_file = folder.folder_path.join("bridge.address");
        let text = address.into_os_string().into_string().map_err(|path| {
            io::Error::other(format!("the terminal socket address is not text: {path:?}"))
        })?;
        write_file_atomically(&address_file, text, RUN_FOLDER_FILE_MODE)
            .await
            .map_err(io::Error::other)?;
        Ok(Self {
            listener: Mutex::new(listener),
            reader,
            admit: check.admission_check(),
            address_file,
            program_file,
            _short_folder: short_folder,
        })
    }

    /// A refused connection has no identity, so HTTP can answer a refusal without dispatching.
    pub(super) async fn accept(&self) -> io::Result<(LocalSocketStream, Option<ProcessRecord>)> {
        let stream = self.listener.lock().await.accept().await?;
        timeout(Duration::from_secs(5), self.identify(stream)).await?
    }

    async fn identify(
        &self,
        stream: LocalSocketStream,
    ) -> io::Result<(LocalSocketStream, Option<ProcessRecord>)> {
        let (stream, peer) = self.reader.read_peer_process(stream).await?;
        let Some(process) = peer? else {
            return Ok((stream, None));
        };
        let admission = (self.admit)(process.clone(), false)
            .await
            .map_err(io::Error::other)?;
        // A provider hook's exceptional admission is only for its dedicated IPC methods.
        if admission != CallerAdmission::TokenRequired {
            return Ok((stream, None));
        }
        let record = tokio::task::spawn_blocking(move || process.record()).await??;
        Ok((stream, record))
    }

    async fn serve_native(self, bridge: Arc<Bridge>, token: Arc<BearerToken>) {
        let mut calls = JoinSet::new();
        loop {
            match accept_with_capacity(&mut calls, self.accept()).await {
                Ok((stream, record)) => {
                    let caller = record.map(|process| Caller {
                        process,
                        place: None,
                    });
                    calls.spawn(Arc::clone(&bridge).connection(stream, caller, Arc::clone(&token)));
                }
                Err(error) => {
                    tracing::warn!(%error, "a terminal connection could not be accepted");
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
                    tracing::error!(%error, "a terminal request ended early");
                }
            }
            accepted = &mut accept, if calls.len() < MAX_CALLS_IN_FLIGHT => return accepted,
        }
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        for file in std::iter::once(&self.address_file).chain(self.program_file.as_ref()) {
            if let Err(error) = std::fs::remove_file(file)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "the terminal address could not be removed");
            }
        }
    }
}
