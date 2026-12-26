//! The run folder the daemon's socket, the askpass program's socket and the session token live
//! in: private to the person, cleared of each socket a crashed daemon left behind while a daemon
//! that still answers there keeps it, and given a new session token at every bind.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::{
    DaemonRunFolder, EntryIdentity, PublishedAddress, RunFile, RunFolderRefused, SocketPathEntry,
    check_private_run_folder, connect_socket, create_private_run_folder, read_socket_path_entry,
};
use sidekicks_std::file::atomic_write::{AtomicWriteError, write_failure};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::random_hex::random_hex;
use tokio::task::JoinError;

use crate::daemon::already_running_error::{DaemonAlreadyRunningError, HeldPlace};
use crate::ipc::local_gateway::LocalGateway;

// The session token's size: 256 bits from the system's secure random source.
const SESSION_TOKEN_BYTES: usize = 32;

/// Why the run folder could not be prepared or the socket bound.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunFolderError {
    /// Another daemon answers on the socket, or bound it first.
    #[error(transparent)]
    AlreadyRunning(#[from] DaemonAlreadyRunningError),
    /// The folder could not be made.
    #[error("the run folder could not be made")]
    Folder(#[source] io::Error),
    /// The folder is not private to this account.
    #[error(transparent)]
    Refused(#[from] RunFolderRefused),
    /// The socket left there could not be read, probed or removed.
    #[error("the socket left in the run folder could not be read, probed or removed")]
    LeftSocket(#[source] io::Error),
    /// Something other than a socket stands at a socket's path, which the start never removes.
    #[error("{} is not a socket, so the daemon cannot bind there", path.display())]
    NotASocket {
        /// The socket's path.
        path: PathBuf,
    },
    /// The blocking task that prepared the folder ended before it finished.
    #[error("the run folder's preparation ended before it finished")]
    Interrupted(#[source] JoinError),
    /// The socket could not be bound.
    #[error("the daemon's socket could not be bound")]
    Bind(#[source] io::Error),
    /// The session token could not be written.
    #[error(transparent)]
    Token(#[from] AtomicWriteError),
}

/// Mints a session token, new at every bind, so an earlier bind's token opens no connection. Fails
/// when the system gives no random bytes.
pub(crate) fn mint_session_token() -> Result<String, getrandom::Error> {
    random_hex(SESSION_TOKEN_BYTES)
}

/// Makes the run folder ready for the daemon's binds: creates it readable by the person alone,
/// refuses one another account could reach, and removes unanswered socket files for the daemon
/// and, where bound, askpass. Returns [`RunFolderError::AlreadyRunning`] when either endpoint is
/// serving and [`RunFolderError::NotASocket`] when another entry occupies a socket's path.
pub(crate) async fn prepare_run_folder(run_folder: &DaemonRunFolder) -> Result<(), RunFolderError> {
    let folder_path = run_folder.folder_path.clone();
    let socket_paths = [
        Some(run_folder.socket_path.clone()),
        run_folder.askpass_socket_path(),
    ];
    let entries = tokio::task::spawn_blocking(move || {
        create_private_run_folder(&folder_path).map_err(RunFolderError::Folder)?;
        check_private_run_folder(&folder_path)?;
        socket_paths
            .into_iter()
            .flatten()
            .map(|path| read_socket_path_entry(&path).map(|entry| (path, entry)))
            .collect::<io::Result<Vec<_>>>()
            .map_err(RunFolderError::LeftSocket)
    })
    .await
    .map_err(RunFolderError::Interrupted)??;
    for (path, entry) in entries {
        clear_left_socket(&path, entry).await?;
    }
    Ok(())
}

/// Binds the daemon's socket in the prepared run folder through `start_gateway`, then writes
/// `session_token`, which the gateway's handshake checks, readable by the person alone and
/// replacing the previous bind's file all at once. Fails with [`RunFolderError::AlreadyRunning`]
/// when another start bound the socket first; a failed write stops the gateway again.
pub(crate) async fn bind_socket(
    start_gateway: impl FnOnce() -> io::Result<LocalGateway>,
    run_folder: &DaemonRunFolder,
    session_token: String,
) -> Result<LocalGateway, RunFolderError> {
    let gateway = match start_gateway() {
        Ok(gateway) => gateway,
        // Another start bound the socket between this start's check of the folder and its bind.
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            return Err(DaemonAlreadyRunningError {
                held_place: HeldPlace::Socket(run_folder.socket_path.clone()),
                source: Some(Box::new(error)),
            }
            .into());
        }
        Err(error) => return Err(RunFolderError::Bind(error)),
    };
    if let Err(error) = write_run_file(run_folder, RunFile::Token, session_token).await {
        gateway.stop().await;
        return Err(error.into());
    }
    Ok(gateway)
}

/// Publish a service token or status on the blocking pool. Fail on interruption,
/// an unsafe or failed write or a failed flush.
pub(super) async fn write_run_file(
    run: &DaemonRunFolder,
    file: RunFile,
    contents: impl AsRef<[u8]> + Send + 'static,
) -> Result<(), AtomicWriteError> {
    let folder = run.clone();
    tokio::task::spawn_blocking(move || {
        write_run_file_blocking(&folder, file, contents.as_ref()).map(drop)
    })
    .await
    .map_err(|failure| AtomicWriteError::Interrupted {
        path: file.path(run),
        failure,
    })?
}

/// Publish on this thread, retaining the bridge address for cleanup. Report a
/// failed write separately from a failed flush or confirmation after publication.
pub(super) fn write_run_file_blocking(
    run: &DaemonRunFolder,
    file: RunFile,
    contents: &[u8],
) -> Result<Option<PublishedAddress>, AtomicWriteError> {
    let Some(publication) = file
        .replace(run, contents)
        .map_err(|error| write_failure(&file.path(run), error))?
    else {
        return Ok(None);
    };
    publication
        .finish(run)
        .map_err(|failure| AtomicWriteError::FlushFolder {
            path: file.path(run),
            failure,
        })
}

/// Removes the socket file at `path` when nobody answers on it, `entry` being what stands there.
pub(super) async fn clear_left_socket(
    path: &Path,
    entry: SocketPathEntry,
) -> Result<(), RunFolderError> {
    match entry {
        // A named pipe leaves no file to clean. Only the exclusive bind is authoritative.
        SocketPathEntry::Absent | SocketPathEntry::NamedPipe => return Ok(()),
        SocketPathEntry::Other => {
            return Err(RunFolderError::NotASocket {
                path: path.to_path_buf(),
            });
        }
        SocketPathEntry::Socket(_) => {}
    }
    match connect_socket(path).await {
        Ok(_answering) => Err(DaemonAlreadyRunningError {
            held_place: HeldPlace::Socket(path.to_path_buf()),
            source: None,
        }
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            let SocketPathEntry::Socket(identity) = entry else {
                return Err(RunFolderError::LeftSocket(error));
            };
            let path = path.to_path_buf();
            tokio::task::spawn_blocking(move || remove_left_socket_file(path, identity))
                .await
                .map_err(RunFolderError::Interrupted)?
        }
        Err(error) => Err(RunFolderError::LeftSocket(error)),
    }
}

fn remove_left_socket_file(path: PathBuf, identity: EntryIdentity) -> Result<(), RunFolderError> {
    match read_socket_path_entry(&path).map_err(RunFolderError::LeftSocket)? {
        SocketPathEntry::Socket(current) if current == identity => std::fs::remove_file(&path)
            .none_if_missing()
            .map(drop)
            .map_err(RunFolderError::LeftSocket),
        SocketPathEntry::Socket(_) | SocketPathEntry::Absent => Ok(()),
        SocketPathEntry::Other | SocketPathEntry::NamedPipe => {
            Err(RunFolderError::NotASocket { path })
        }
    }
}

#[cfg(test)]
mod tests {
    use interprocess::local_socket::traits::tokio::Listener as _;
    use sidekicks_platforms::{
        CAN_BIND_A_SOCKET_LISTENER, DaemonRunFolder, SocketPathEntry, askpass_socket_path,
        bind_socket_listener, create_private_folder, read_socket_path_entry,
    };

    use super::{RunFolderError, prepare_run_folder, remove_left_socket_file};

    // Fails when anything but a socket at the socket's path is probed, where a connect refused on a
    // regular file would delete it.
    #[tokio::test]
    async fn a_file_at_the_socket_s_path_refuses_the_start_and_is_kept() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let folder_path = scratch.path().join("run");
        create_private_folder(&folder_path).expect("the run folder is made");
        let socket_path = folder_path.join("daemon.sock");
        std::fs::write(&socket_path, b"").expect("a regular file stands at the socket's path");
        let result = prepare_run_folder(&DaemonRunFolder {
            token_path: folder_path.join("daemon.token"),
            status_path: folder_path.join("service-status.json"),
            folder_path,
            socket_path: socket_path.clone(),
        })
        .await;

        assert!(
            matches!(result, Err(RunFolderError::NotASocket { .. })),
            "{result:?}"
        );
        assert!(
            socket_path.exists(),
            "the file at the socket's path is kept"
        );
    }

    #[tokio::test]
    async fn preparation_only_touches_askpass_where_it_binds_a_socket() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let folder_path = scratch.path().join("run");
        create_private_folder(&folder_path).expect("the run folder is made");
        let askpass_path = askpass_socket_path(&folder_path);
        if CAN_BIND_A_SOCKET_LISTENER {
            let mut listener =
                bind_socket_listener(&askpass_path).expect("the test binds the askpass socket");
            listener.do_not_reclaim_name_on_drop();
            drop(listener);
            let SocketPathEntry::Socket(original) =
                read_socket_path_entry(&askpass_path).expect("the stale socket reads")
            else {
                panic!("the dropped listener left a socket");
            };
            // Keep the former inode allocated while a second start replaces the socket.
            std::fs::rename(&askpass_path, folder_path.join("original"))
                .expect("the former socket moves aside");
            let mut replacement =
                bind_socket_listener(&askpass_path).expect("the replacement binds");
            remove_left_socket_file(askpass_path.clone(), original)
                .expect("the old socket is no longer at this name");
            assert!(askpass_path.exists(), "the replacement socket is kept");
            replacement.do_not_reclaim_name_on_drop();
            drop(replacement);
        } else {
            std::fs::write(&askpass_path, b"user file").expect("the unused name holds a file");
        }

        let result = prepare_run_folder(&DaemonRunFolder {
            token_path: folder_path.join("daemon.token"),
            status_path: folder_path.join("service-status.json"),
            socket_path: folder_path.join("daemon.sock"),
            folder_path,
        })
        .await;

        assert!(result.is_ok(), "{result:?}");
        if CAN_BIND_A_SOCKET_LISTENER {
            assert!(
                !askpass_path.exists(),
                "the stale askpass socket is removed"
            );
        } else {
            assert_eq!(
                std::fs::read(&askpass_path).expect("the unused name still holds the file"),
                b"user file"
            );
        }
    }
}
