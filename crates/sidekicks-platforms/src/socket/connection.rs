//! Local socket connections, including dials that need proof of the serving process.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use interprocess::local_socket::traits::StreamCommon as _;
use notify::{Config, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher as _};
use tokio::sync::watch;

use crate::{EntryIdentity, PathRules, PinnedProcess, UnixDomainStream};

/// A socket paired with the process pinned at connection time.
pub struct PinnedUnixDomainStream {
    stream: UnixDomainStream,
    peer: PinnedProcess,
}

/// A service exchange requires a private endpoint. A listener probe returns no stream.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SocketUse {
    /// An automatically selected provider service.
    Service,
    /// A process lookup without any application traffic.
    Probe,
}

impl PinnedUnixDomainStream {
    /// Opens a provider service's private socket and pins the peer before handing either to
    /// the caller. Returns `None` when the peer ended. Fails on a refused connect, inspection
    /// failure or change of listener.
    pub async fn connect(path: &Path) -> io::Result<Option<Self>> {
        Self::dial(path, SocketUse::Service).await
    }

    /// Identifies a listener and drops its stream without sending any data.
    pub(crate) async fn probe(path: &Path) -> io::Result<Option<PinnedProcess>> {
        Ok(Self::dial(path, SocketUse::Probe)
            .await?
            .map(|dial| dial.peer))
    }

    async fn dial(path: &Path, purpose: SocketUse) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            // The kernel supplies the original peer directly for both purposes.
            let stream = crate::connect_unix_domain_socket(path).await?;
            tokio::task::spawn_blocking(move || {
                if purpose == SocketUse::Service
                    && stream.peer_creds().map_err(peer_read_error)?.euid()
                        != Some(nix::unistd::geteuid().as_raw())
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the listener belongs to another account",
                    ));
                }
                let process = crate::read_peer_process(&stream).map_err(peer_read_error)?;
                Ok(process.map(|peer| Self { stream, peer }))
            })
            .await
            .map_err(io::Error::other)?
        }
        #[cfg(windows)]
        {
            let path = path.to_owned();
            let Some((stream, peer)) = tokio::task::spawn_blocking(move || {
                crate::windows::caller_process::connect_pinned(&path, purpose)
            })
            .await??
            else {
                return Ok(None);
            };
            Ok(Some(Self { stream, peer }))
        }
    }

    /// Watches the advertised folder and the current link target before dialing a newly started
    /// service. The caller owns the startup deadline. Only a missing or unserved socket waits
    /// for a change. Watch and peer inspection failures end the dial.
    pub async fn connect_when_listening(path: &Path) -> io::Result<Option<Self>> {
        // The service creates its own socket folder with its own access rules.
        let mut previous = None;
        loop {
            let socket = path.to_owned();
            let retired = previous.take();
            let Some(mut watch) = tokio::task::spawn_blocking(move || {
                drop(retired);
                SocketWatch::start(&socket)
            })
            .await??
            else {
                // A folder changed during registration. Resolve it again under the same deadline.
                continue;
            };
            // Dial the advertised address, even if its link changed while setting up the watch.
            // The platform resolves long addresses without opening a Windows socket as a file.
            let mut retry = Duration::from_millis(10);
            loop {
                let refused = match Self::connect(path).await {
                    Err(error) if found_no_listener(&error) => {
                        error.kind() == io::ErrorKind::ConnectionRefused
                    }
                    result => return result,
                };
                // A bind publishes the socket before listen can accept a connection. There is
                // no second filesystem event for listen. Retry only that refusal, with backoff
                // under the caller's deadline. A missing path needs a filesystem change.
                tokio::select! {
                    result = watch.changed.changed() => {
                        result.map_err(io::Error::other)?;
                        if let Some(error) = &*watch.changed.borrow() {
                            return Err(io::Error::other(error.clone()));
                        }
                        // A move can invalidate an inode watch even if the same folder came back.
                        previous = watch.watcher.take();
                        break;
                    }
                    () = tokio::time::sleep(retry), if refused => {
                        retry = (retry * 2).min(Duration::from_secs(1));
                    }
                }
            }
        }
    }

    /// The open stream and its original peer.
    pub fn into_parts(self) -> (UnixDomainStream, PinnedProcess) {
        (self.stream, self.peer)
    }
}

// A single watcher covers the advertised and target folders plus each one's parent, so
// replacement of a folder is visible even where the watch stays on its previous inode.
struct SocketWatch {
    watcher: Option<RecommendedWatcher>,
    changed: watch::Receiver<Option<String>>,
}

impl SocketWatch {
    fn start(path: &Path) -> io::Result<Option<Self>> {
        let paths = socket_folders(path)?;
        let (changes, changed) = watch::channel(None);
        let addresses = paths.addresses.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                if let Ok(event) = &event
                    && !event.need_rescan()
                    && !event.paths.is_empty()
                    && !event.paths.iter().any(|changed| {
                        let changed = PathRules::NATIVE.comparable_components(changed);
                        addresses.iter().any(|address| {
                            PathRules::NATIVE
                                .comparable_components(address)
                                .starts_with(&changed)
                        })
                    })
                {
                    return;
                }
                changes.send_modify(|failure| {
                    if let Err(error) = event {
                        *failure = Some(error.to_string());
                    }
                });
            },
            Config::default().with_event_kinds(
                EventKindMask::CREATE | EventKindMask::REMOVE | EventKindMask::MODIFY_NAME,
            ),
        )
        .map_err(io::Error::other)?;
        for (folder, _) in &paths.folders {
            if let Err(error) = watcher.watch(folder, RecursiveMode::NonRecursive) {
                if socket_folders(path)? != paths {
                    return Ok(None);
                }
                return Err(io::Error::other(error));
            }
        }
        // This also catches an intermediate folder created before its ancestor was watched.
        if socket_folders(path)? != paths {
            return Ok(None);
        }
        Ok(Some(Self {
            watcher: Some(watcher),
            changed,
        }))
    }
}

impl Drop for SocketWatch {
    fn drop(&mut self) {
        // On success or cancellation the watcher may have a thread to join.
        if let Some(watcher) = self.watcher.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            drop(runtime.spawn_blocking(move || drop(watcher)));
        }
    }
}

#[derive(Default, PartialEq, Eq)]
struct SocketPaths {
    folders: Vec<(PathBuf, EntryIdentity)>,
    addresses: Vec<PathBuf>,
}

fn socket_folders(path: &Path) -> io::Result<SocketPaths> {
    let mut paths = SocketPaths::default();
    let target = match crate::read_socket_link(path) {
        Ok(link) => link,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    for socket in [Some(path), target.as_deref()].into_iter().flatten() {
        let folder = socket.parent().ok_or(io::ErrorKind::InvalidInput)?;
        // A link may precede even its target folder. Follow its nearest existing ancestor
        // until the folder appears. Neither resolution nor identity reads open a socket leaf.
        for ancestor in folder.ancestors() {
            let existing = match crate::real_path(ancestor) {
                Ok(existing) => existing,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let rest = socket
                .strip_prefix(ancestor)
                .expect("the folder is an ancestor of the socket");
            paths.addresses.push(existing.join(rest));
            for candidate in existing.ancestors().take(2) {
                if paths
                    .folders
                    .iter()
                    .any(|(watched, _)| watched == candidate)
                {
                    continue;
                }
                let entry = match crate::entry_identity(candidate) {
                    Ok(entry) => entry,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                paths.folders.push((candidate.to_owned(), entry.identity));
            }
            break;
        }
    }
    if paths.folders.is_empty() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(paths)
}

/// A missing process-table entry after a successful dial never proves the socket is vacant.
pub(crate) fn peer_read_error(error: io::Error) -> io::Error {
    if found_no_listener(&error) {
        io::Error::other(error)
    } else {
        error
    }
}

/// Whether a connect to a local socket failed because nothing listens there: no socket at the
/// path, or a socket file no listener serves.
pub fn found_no_listener(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}
