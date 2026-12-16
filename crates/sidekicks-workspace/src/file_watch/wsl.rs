//! Watches run where the files live. The distribution arms and filters inotify on its own
//! disk, so even a rescan crosses the channel only as bounded change notices.

use sidekicks_std::missing_entry::is_missing_entry;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use notify::{RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{HeldFolder, HeldFolderPlace, Spawner, inotify_watch_ceiling};
use sidekicks_std::error_description::describe_error;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Mutex;

use super::{ChangeFeed, FileWatch, FileWatchError, FileWatchNotice, WatchedRoot};
use crate::git::worktree::watch::ReadWatchCeiling;
use crate::git::worktree::watch::ignored_paths::{
    TreeCoverage, count_git_folder_watches, count_kept_folders, git_folder_roots,
};

/// An operation on the distribution's own files and kernel watches.
#[derive(Serialize, Deserialize)]
pub struct Request(Action);

impl Operation for Request {
    const SERVICE: &'static str = "watch";
}

#[derive(Serialize, Deserialize)]
enum Action {
    Count(Observe, Vec<PathBuf>),
    Observe(Observe),
    Hold(PathBuf),
    Digest {
        root: PathBuf,
        paths: Option<Vec<PathBuf>>,
    },
    AnyFolder(Vec<PathBuf>),
    Events(PathBuf),
}

/// The watched paths together with the rules used when arming and rescanning them.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Observe {
    /// A checkout or plain folder, including registered paths under ignored folders.
    Tree {
        root: PathBuf,
        coverage: TreeCoverage,
    },
    /// The checkout's private and shared Git directories.
    Git(Vec<PathBuf>),
}

#[derive(Serialize, Deserialize)]
enum Notice {
    Changed(Vec<PathBuf>),
    Incomplete,
    Removed(PathBuf),
    Failed(String),
}

impl Observe {
    /// Count against the kernel limit in the same place as the watch.
    pub(crate) async fn cost(
        &self,
        spawner: &Spawner,
        place: Option<&Place>,
        git: Vec<PathBuf>,
        read: ReadWatchCeiling,
    ) -> io::Result<Option<(u64, u64)>> {
        if let Some(Place::Wsl(place)) = place {
            wsl::request(spawner, place, &Request(Action::Count(self.clone(), git))).await
        } else {
            self.clone().count(git, read).await
        }
    }

    async fn count(
        self,
        git: Vec<PathBuf>,
        read: ReadWatchCeiling,
    ) -> io::Result<Option<(u64, u64)>> {
        tokio::task::spawn_blocking(move || {
            let Some(ceiling) = read()? else {
                return Ok(None);
            };
            let count = match self {
                Self::Tree { root, coverage } => {
                    count_kept_folders(&root, move |path| coverage.keeps(path))
                        + count_git_folder_watches(&git)
                }
                Self::Git(roots) => count_git_folder_watches(&roots),
            };
            Ok(Some((ceiling, count)))
        })
        .await?
    }

    fn roots(self) -> Vec<WatchedRoot> {
        match self {
            Self::Git(folders) => git_folder_roots(&folders),
            Self::Tree { root, coverage } => vec![WatchedRoot {
                path: root,
                filter: coverage.filter(),
            }],
        }
    }
}

/// A watch, owned by this process or by the selected distribution for the life of the stream.
pub(crate) struct ObservedFolders<W> {
    roots: Vec<PathBuf>,
    feed: Feed<W>,
}

enum Feed<W> {
    Local(Box<FileWatch<W>>),
    Distribution(Box<WslStream>),
    Ended,
}

impl<W: Watcher + Send + 'static> ObservedFolders<W> {
    /// Arm the watch before returning the roots. Native test feeds can still inject a change.
    pub(crate) async fn start(
        spawner: &Spawner,
        place: Option<&Place>,
        observation: Observe,
    ) -> Result<(Self, Option<ChangeFeed>), FileWatchError> {
        if let Some(Place::Wsl(place)) = place {
            let mut stream = wsl::open(spawner, place, &Request(Action::Observe(observation)))
                .await
                .map_err(FileWatchError::Interrupted)?;
            let roots = stream
                .read_reply()
                .await
                .map_err(FileWatchError::Interrupted)?;
            Ok((
                Self {
                    roots,
                    feed: Feed::Distribution(Box::new(stream)),
                },
                None,
            ))
        } else {
            let (watch, feed) = FileWatch::<W>::start(observation.roots()).await?;
            let roots = watch.roots().to_vec();
            Ok((
                Self {
                    roots,
                    feed: Feed::Local(Box::new(watch)),
                },
                Some(feed),
            ))
        }
    }

    /// The paths as resolved by the kernel that installed the watch.
    pub(crate) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The next batch. A canceled read resumes at the same frame boundary.
    pub(crate) async fn next_notice(&mut self) -> Option<FileWatchNotice> {
        let notice = match &mut self.feed {
            Feed::Local(watch) => return watch.next_notice().await,
            Feed::Ended => return None,
            Feed::Distribution(stream) => stream.read_reply().await,
        };
        let error = match notice {
            Ok(Notice::Changed(paths)) => return Some(FileWatchNotice::Changed(paths)),
            Ok(Notice::Incomplete) => return Some(FileWatchNotice::Incomplete),
            Ok(Notice::Removed(root)) => FileWatchError::RootRemoved { root },
            Ok(Notice::Failed(message)) => FileWatchError::Interrupted(io::Error::other(message)),
            Err(error) => FileWatchError::Interrupted(error),
        };
        self.feed = Feed::Ended;
        Some(FileWatchNotice::Failed(error))
    }
}

/// A live directory handle. Its owner can follow the folder even when the old path disappears.
pub(crate) enum HeldDirectory {
    /// This machine's handle.
    Local(Arc<HeldFolder>),
    /// The distribution retains the handle while this stream is open.
    Distribution(Mutex<WslStream>),
}

impl HeldDirectory {
    /// Hold the worktree by its directory identity.
    pub(crate) async fn open(
        spawner: &Spawner,
        place: Option<&Place>,
        path: PathBuf,
    ) -> io::Result<Self> {
        if let Some(Place::Wsl(place)) = place {
            let mut stream = wsl::open(spawner, place, &Request(Action::Hold(path))).await?;
            stream.read_reply::<()>().await?;
            Ok(Self::Distribution(Mutex::new(stream)))
        } else {
            let folder = tokio::task::spawn_blocking(move || HeldFolder::open(&path)).await??;
            Ok(Self::Local(Arc::new(folder)))
        }
    }

    /// Ask the original handle where the directory lives now.
    pub(crate) async fn location(&self) -> HeldFolderPlace {
        match self {
            Self::Local(folder) => {
                let folder = Arc::clone(folder);
                tokio::task::spawn_blocking(move || folder.read_place())
                    .await
                    .unwrap_or_else(|error| HeldFolderPlace::Unreadable(error.into()))
            }
            Self::Distribution(stream) => {
                let mut stream = stream.lock().await;
                let result = async {
                    stream.write_all(&[1]).await?;
                    stream.read_reply::<Option<PathBuf>>().await
                }
                .await;
                match result {
                    Ok(Some(path)) => HeldFolderPlace::Standing(path),
                    Ok(None) => HeldFolderPlace::Removed,
                    Err(error) => HeldFolderPlace::Unreadable(error),
                }
            }
        }
    }
}

/// The fallback tick reads the same entry metadata where it watches.
pub(crate) async fn digest(
    spawner: &Spawner,
    place: &sidekicks_contracts::place::WslPlace,
    root: PathBuf,
    paths: Option<Vec<PathBuf>>,
) -> io::Result<Vec<crate::git::worktree::watch::slow_tick::StatusEntry>> {
    let mut stream = wsl::open(spawner, place, &Request(Action::Digest { root, paths })).await?;
    let mut rows = Vec::new();
    while let Some(chunk) = stream
        .read_reply::<Option<Vec<crate::git::worktree::watch::slow_tick::StatusEntry>>>()
        .await?
    {
        rows.extend(chunk);
    }
    Ok(rows)
}

/// Check a batch of changed paths together before rereading Git's ignore rules.
pub(crate) async fn contains_folder(
    spawner: &Spawner,
    place: Option<&Place>,
    paths: Vec<PathBuf>,
) -> bool {
    if let Some(Place::Wsl(place)) = place {
        wsl::request(spawner,place,&Request(Action::AnyFolder(paths))).await.unwrap_or_else(|error|{
            tracing::warn!(%error,"the changed paths could not be read, refreshing Git's ignore rules");
            true
        })
    } else {
        has_a_folder(paths).await
    }
}

// Whether a batch of changed paths includes a directory that still exists.
async fn has_a_folder(paths: Vec<PathBuf>) -> bool {
    let read = tokio::task::spawn_blocking(move || {
        paths
            .iter()
            .any(|path| match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata.is_dir(),
                Err(error) if is_missing_entry(&error) => false,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a new entry in a working folder could not be read"
                    );
                    false
                }
            })
    })
    .await;
    match read {
        Ok(has_a_folder) => has_a_folder,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a working folder's changed entries could not be read, so what git ignores is not \
                 read again"
            );
            false
        }
    }
}

/// Serve a watch until the last subscriber or the daemon disconnects.
pub async fn serve(
    _spawner: &Spawner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    match serde_json::from_value(arguments)? {
        Action::Events(path) => serve_events(path, stream).await,
        Action::Digest { root, paths } => {
            let digest = crate::git::worktree::watch::slow_tick::read_entries(root, paths).await?;
            for chunk in digest.chunks(super::CHANGE_BATCH_LIMIT) {
                stream.reply(&Some(chunk)).await?;
            }
            stream.reply(&()).await
        }
        Action::AnyFolder(paths) => {
            let found = has_a_folder(paths).await;
            stream.reply(&found).await
        }
        Action::Count(coverage, git) => {
            stream
                .reply(&coverage.count(git, inotify_watch_ceiling).await?)
                .await
        }
        Action::Observe(coverage) => {
            let (mut watch, _feed) = FileWatch::<RecommendedWatcher>::start(coverage.roots())
                .await
                .map_err(io::Error::other)?;
            stream.reply(watch.roots()).await?;
            let (mut owner, mut sender) = stream.split();
            let mut closed = [0];
            loop {
                tokio::select! {
                    result=owner.read(&mut closed)=>return result.map(|_|()),
                    notice=watch.next_notice()=>{
                        let notice=match notice{
                            None=>return Ok(()),
                            Some(FileWatchNotice::Changed(paths))=>Notice::Changed(paths),
                            Some(FileWatchNotice::Incomplete)=>Notice::Incomplete,
                            Some(FileWatchNotice::Failed(FileWatchError::RootRemoved{root}))=>Notice::Removed(root),
                            Some(FileWatchNotice::Failed(error))=>Notice::Failed(describe_error(&error)),
                        };
                        sender.reply(&notice).await?;
                    }
                }
            }
        }
        Action::Hold(path) => {
            let held =
                Arc::new(tokio::task::spawn_blocking(move || HeldFolder::open(&path)).await??);
            stream.reply(&()).await?;
            while stream.read(&mut [0]).await? != 0 {
                let folder = Arc::clone(&held);
                let path = match tokio::task::spawn_blocking(move || folder.read_place()).await? {
                    HeldFolderPlace::Standing(path) => Some(path),
                    HeldFolderPlace::Removed => None,
                    HeldFolderPlace::Unreadable(error) => return Err(error),
                };
                stream.reply(&path).await?;
            }
            Ok(())
        }
    }
}

/// A recursive watch that retains event kinds and rename pairs for workflow triggers.
pub struct EventWatch {
    /// The parent for a file or the directory itself, resolved in the target place.
    pub root: PathBuf,
    events: Events,
}

enum Events {
    Native {
        _watcher: RecommendedWatcher,
        changes: tokio::sync::mpsc::Receiver<notify::Result<notify::Event>>,
        overflow: Arc<std::sync::atomic::AtomicBool>,
    },
    Distribution(WslStream),
}

impl EventWatch {
    /// Resolve the directory and begin observing it before returning to the trigger.
    pub async fn open(spawner: &Spawner, place: Option<&Place>, path: PathBuf) -> io::Result<Self> {
        if let Some(Place::Wsl(place)) = place {
            let mut stream = wsl::open(spawner, place, &Request(Action::Events(path))).await?;
            let root = stream.read_reply().await?;
            Ok(Self {
                root,
                events: Events::Distribution(stream),
            })
        } else {
            Self::native(path).await
        }
    }

    async fn native(path: PathBuf) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose an absolute file or folder path.",
                ));
            }
            let path = std::fs::canonicalize(path)?;
            let root = if path.is_file() {
                path.parent().unwrap_or(&path).to_owned()
            } else {
                path.clone()
            };
            let (feed, changes) = tokio::sync::mpsc::channel(super::FEED_CAPACITY);
            let overflow = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let lost = Arc::clone(&overflow);
            let mut watcher =
                notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                    if event.as_ref().is_ok_and(|event| event.kind.is_access()) {
                        return;
                    }
                    if let Err(tokio::sync::mpsc::error::TrySendError::Full(_)) =
                        feed.try_send(event)
                    {
                        lost.store(true, std::sync::atomic::Ordering::Release);
                    }
                })
                .map_err(io::Error::other)?;
            watcher
                .watch(&path, notify::RecursiveMode::Recursive)
                .map_err(io::Error::other)?;
            Ok(Self {
                root,
                events: Events::Native {
                    _watcher: watcher,
                    changes,
                    overflow,
                },
            })
        })
        .await?
    }

    /// Wait for one file event. A failed watch must be replaced before processing more events.
    pub async fn next_event(&mut self) -> io::Result<notify::Event> {
        match &mut self.events {
            Events::Native {
                changes, overflow, ..
            } => {
                let event = changes
                    .recv()
                    .await
                    .ok_or_else(|| io::Error::other("The file watch ended."))?;
                if overflow.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    return Err(io::Error::other("The file watch fell behind."));
                }
                event.map_err(io::Error::other)
            }
            Events::Distribution(stream) => stream.read_reply().await,
        }
    }
}

async fn serve_events(path: PathBuf, mut stream: WslStream) -> io::Result<()> {
    let mut watch = EventWatch::native(path).await?;
    stream.reply(&watch.root).await?;
    let (mut owner, mut sender) = stream.split();
    let mut closed = [0];
    loop {
        tokio::select! {
            result=owner.read(&mut closed)=>return result.map(|_|()),
            result=watch.next_event()=>sender.reply(&result?).await?,
        }
    }
}
