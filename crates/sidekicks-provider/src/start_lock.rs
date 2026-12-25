//! A provider's whole-file service start lock, taken where the service runs.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use sidekicks_platforms::{
    CAN_LINK_A_SOCKET, EntryIdentity, PrivateFileLock, SocketPathEntry, connect_unix_domain_socket,
    entry_changed_at, entry_identity, found_no_listener, read_socket_link,
    read_unix_domain_socket_path_entry, remove_socket_link,
};
use tokio_util::sync::CancellationToken;

/// A startup and its outstanding filesystem operations retain the same lock.
pub type ServiceStartLock = Arc<PrivateFileLock>;

/// The advertised entry and physical socket observed before a probe. A rebinding at either
/// name must not turn a vacancy or an identified listener into authority over its successor.
#[derive(PartialEq, Eq)]
pub struct ServiceSocketEntry {
    link: Option<(PathBuf, EntryIdentity, SystemTime)>,
    socket: Option<(EntryIdentity, SystemTime)>,
}

impl ServiceSocketEntry {
    /// Reads the socket and any advertising link. Refuses link chains and non-socket targets.
    pub async fn read(path: &Path) -> io::Result<Self> {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || Self::observe(&path)).await?
    }

    /// The physical address when the advertised path is a link.
    pub fn target(&self) -> Option<&Path> {
        self.link.as_ref().map(|(target, ..)| target.as_path())
    }

    /// Whether nothing occupied the advertised name. A dangling link still occupies it.
    pub fn is_absent(&self) -> bool {
        self.link.is_none() && self.socket.is_none()
    }

    /// Fails if anything replaced either entry across the probe. Blocking.
    pub fn require_unchanged(&self, path: &Path) -> io::Result<()> {
        if *self != Self::observe(path)? {
            return Err(io::Error::other("the provider's socket changed"));
        }
        Ok(())
    }

    fn observe(path: &Path) -> io::Result<Self> {
        let link = if let Some(target) = read_socket_link(path)? {
            let entry = entry_identity(path)?;
            if !entry.metadata.file_type().is_symlink() {
                return Err(io::Error::other("the provider's socket link changed"));
            }
            Some((target, entry.identity, entry_changed_at(&entry.metadata)?))
        } else {
            None
        };
        let address = link.as_ref().map_or(path, |(target, ..)| target.as_path());
        let socket = match read_unix_domain_socket_path_entry(address)? {
            SocketPathEntry::Absent => None,
            SocketPathEntry::Socket(id) => {
                let entry = entry_identity(address)?;
                if entry.identity != id {
                    return Err(io::Error::other("the provider's socket changed"));
                }
                Some((id, entry_changed_at(&entry.metadata)?))
            }
            SocketPathEntry::Other | SocketPathEntry::NamedPipe => {
                return Err(io::Error::other("the provider's socket path is occupied"));
            }
        };
        Ok(Self { link, socket })
    }
}

/// Holds the provider's start lock until dropped. Fails at the deadline or on I/O.
pub async fn take_start_lock(path: &Path, deadline: Duration) -> io::Result<ServiceStartLock> {
    let path = path.to_owned();
    let until = Instant::now()
        .checked_add(deadline)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let lock = tokio::task::spawn_blocking(move || PrivateFileLock::acquire(&path, until, &cancel));
    tokio::time::timeout(deadline, lock)
        .await
        .map_err(|_elapsed| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "The provider's start lock was not free within the start's deadline",
            )
        })??
        .map(Arc::new)
}

/// Whether a service answers on the socket. Permission and other inspection errors do not
/// establish vacancy.
pub async fn is_listening(socket: &Path) -> io::Result<bool> {
    match connect_unix_domain_socket(socket).await {
        Ok(_listening) => Ok(true),
        Err(error) if found_no_listener(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Checks the socket under the provider's lock. Refuses unrelated entries. A stale link can block a launch, so
/// remove it only while it still has the unserved target we inspected. An optional expected
/// target limits cleanup after a specific service ends.
pub async fn check_and_clear_socket(
    socket: &Path,
    held: &ServiceStartLock,
    expected: Option<&Path>,
) -> io::Result<bool> {
    if !CAN_LINK_A_SOCKET {
        return is_listening(socket).await;
    }
    let before = ServiceSocketEntry::read(socket).await?;
    let listening = is_listening(socket).await?;
    if !listening {
        let clear =
            before.target().is_some() && (expected.is_none() || before.target() == expected);
        let path = socket.to_owned();
        let hold = Arc::clone(held);
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            let _hold = hold;
            before.require_unchanged(&path)?;
            if !clear {
                return Ok(false);
            }
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            remove_socket_link(&path)
        })
        .await??;
    }
    Ok(listening)
}
