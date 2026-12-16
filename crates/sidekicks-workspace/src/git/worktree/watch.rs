//! The working-folder watch: tells each subscriber on a folder when the tree there changed, and
//! writes a branch changed outside the app back to every session standing in the folder.
//!
//! - One watch per folder, keyed by [`folder_key`] and shared by every hold and every
//!   subscriber; it starts with the first and stops with the last.
//! - A folder takes two watches: its tree, less what git ignores and less its git folder, and its
//!   own git folder for its HEAD and its index, since a linked tree's git folder sits inside the
//!   repository's, out of the tree watch's reach.
//! - Where the machine charges one of the person's watches per folder, a tree whose folders would
//!   pass the machine's limit beside the other folders' is checked on a slow tick instead, and so
//!   is a tree whose watch the limit cut short; each change says which of the two found it.
//! - Changes arriving together reach each subscriber as one change; a staleness raised for a
//!   session's folder from outside the watch goes the same way.
//! - A subscription for a session that works in no folder yet waits, sending nothing, until the
//!   session is followed into one.
//! - The repository there may have moved or gone only when its git folder or a linked tree's
//!   `.git` pointer changes, or the tree's root goes, so only those reach the repository-change
//!   receivers.
//! - Every folder's changes, its watch's start and its end also reach the folder-change
//!   receivers by its key, whether or not a session subscribes, with how its tree is followed.
//! - The daemon's own tree at a folder is held open, so once its root goes the watch reads where it
//!   went: a tree moved while the service runs reaches the tree-move receivers, which follow it,
//!   and its old folder waits unwatched, ticking nothing, until its holders follow it too; a tree
//!   removed, put in the trash or not readable goes on as a root that went, on the slow tick. A
//!   run's setup that finds the root gone before the watch does reads the same handle.
//! - A folder whose root went is watched again once a tree stands there: when its slow tick first
//!   reads it, or when a caller that put one there asks.
//! - The daemon's worktree at a folder moves `-> dirty` or back to `ready` with its event, checked
//!   at the watch's start and before each change goes out, so a reader the change wakes reads it;
//!   it moves `-> merged` with its event once its branch merged back, and from `merged` back to
//!   `ready` once its branch gains commits of its own again, each read after the start is answered
//!   and after the change goes out, so no subscriber waits for it, and only at the start, after a
//!   change in its git folder and once the tree reads clean again.

use std::collections::HashMap;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use notify::{RecommendedWatcher, Watcher};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{WorkingTreeChange, WorkingTreeChangeMode};
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::{Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::held_tree::{HeldTree, TreeLocation, locate_tree};
use crate::file_watch::FileWatchError;
use crate::folder::canonical_path::folder_key;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::event_emitter::WorktreeEventEmitter;
use crate::git::worktree::occupancy::MountOccupancyReader;
use crate::working_folder::{WorkingFolderReadError, read_working_folder};

mod branch_write_back;
mod folder;
mod held_tree;
pub(crate) mod ignored_paths;
mod merged;
pub(crate) mod slow_tick;
mod tree_state;

/// How often a folder too large to watch is checked, and the mount-health re-probe's own tick:
/// what it shows is minutes old at most, while git runs a few times an hour.
pub const SLOW_TICK_INTERVAL: Duration = Duration::from_secs(180);

// Repository changes a receiver may fall behind before it reads a lag, which it answers by
// probing every mount.
const REPOSITORY_CHANGE_CAPACITY: usize = 16;

// Tree moves a receiver may fall behind before it reads a lag; a move is rare, so a lag is only
// logged.
const TREE_MOVE_CAPACITY: usize = 16;

/// The statements the watch prepares on a read connection: a session's working folder, which a
/// subscription and a follow read, and the standing worktree at a folder, which the state moves
/// read.
pub const WORKING_FOLDER_WATCH_STATEMENT_CAPACITY: usize = 2;

/// Folder changes a receiver may fall behind before it reads a lag, which it answers by opening
/// the feed again, since a change was missed.
pub const FOLDER_CHANGE_CAPACITY: usize = 16;

/// Reads the machine's ceiling on the watches one person's programs hold together; `None` where
/// the machine watches a tree whole, so no folder is too large.
pub(crate) type ReadWatchCeiling = fn() -> io::Result<Option<u64>>;

/// What a subscriber is called with on each change of its session's folder.
pub(crate) type WorkingTreeChangeListener = Arc<dyn Fn(WorkingTreeChange) + Send + Sync>;

/// One change the working-folder watch tells of a folder, by the folder's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderWatchChange {
    /// The folder's key, as [`folder_key`] gives it.
    pub key: PathBuf,
    /// What happened to the folder.
    pub kind: FolderWatchChangeKind,
}

/// What happened to a watched folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderWatchChangeKind {
    /// The folder's watch started, its tree changed, or the way its tree is followed changed;
    /// `mode` is how its tree is followed from now on.
    Changed {
        /// A file watch, which tells a change at once, or the slow tick, which tells it minutes
        /// late.
        mode: WorkingTreeChangeMode,
    },
    /// The watch no longer follows the folder.
    Unwatched,
}

/// A worktree the daemon made, moved while the service runs: its folder stands at `new_root`, and
/// git's record of it and its rows still name the old one, unless `git worktree move` moved it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedTree {
    /// The tree.
    pub worktree_id: WorktreeId,
    /// The mount the tree belongs to.
    pub repo_mount_id: RepoMountId,
    /// Its folder as its row stores it.
    pub old_root: PathBuf,
    /// The folder it stands in now, each link resolved.
    pub new_root: PathBuf,
    /// Where every git call on it runs: `None` on macOS and Linux.
    pub place: Option<Place>,
}

/// What a folder-change receiver starts from: how the watch follows each folder whose watch has
/// started, read together with the receiver, and each change after.
pub struct FolderChangeFeed {
    /// How each started folder's tree is followed, by the folder's key.
    pub modes: HashMap<PathBuf, WorkingTreeChangeMode>,
    /// Each change after `modes` was read.
    pub changes: broadcast::Receiver<FolderWatchChange>,
}

/// Opens a [`FolderChangeFeed`] each time it is called; `None` once the watch is gone.
pub type OpenFolderChangeFeed = Arc<dyn Fn() -> Option<FolderChangeFeed> + Send + Sync>;

/// A folder to keep watched: where it is, the repository mount it belongs to, and the place every
/// git call on it runs.
#[derive(Clone, Debug)]
pub struct WatchTarget {
    /// A plain folder has only a file watch until Git is added.
    pub vcs_type: VcsType,
    /// The folder, as stored.
    pub folder: PathBuf,
    /// The mount whose sessions the branch write-back reads.
    pub repo_mount_id: RepoMountId,
    /// Where the folder is: `None` on macOS and Linux.
    pub place: Option<Place>,
}

/// What the working-folder watch runs with.
pub struct WorkingFolderWatcherDeps {
    /// The daemon's git.
    pub git: GitRunner,
    /// The pool a session's working folder is read on.
    pub reads: Arc<DatabaseReadPool>,
    /// The writer a worktree's record that its branch held commits of its own goes through.
    pub writer: Arc<DatabaseWriter>,
    /// The sessions standing in a folder, for the branch write-back.
    pub occupancy: MountOccupancyReader,
    /// Where `session.branch.changed`, `worktree.dirtied`, `worktree.cleaned`, `worktree.merged`
    /// and `worktree.reopened` are appended.
    pub events: Arc<WorktreeEventEmitter>,
    /// The daemon's scheduler, which runs each slow tick.
    pub scheduler: Arc<Scheduler>,
    /// The machine's ceiling on watches, `inotify_watch_ceiling` in the daemon.
    pub read_watch_ceiling: ReadWatchCeiling,
    /// How often a folder on the slow tick is checked, [`SLOW_TICK_INTERVAL`] in the daemon.
    pub slow_tick_interval: Duration,
}

/// Why a folder could not be held, subscribed, followed or raised.
#[derive(Debug, thiserror::Error)]
pub enum WorkingFolderError {
    /// The session's working folder could not be read; `session.notFound` for a session this
    /// daemon holds no row for.
    #[error(transparent)]
    Read(WorkingFolderReadError),
    /// The read did not reach the database.
    #[error("a session's working folder could not be read")]
    Pool(#[from] DatabaseReadError),
    /// The folder's key could not be resolved (a permission refusal).
    #[error("a working folder could not be resolved")]
    Folder(#[source] io::Error),
    /// The folder's watches could not start.
    #[error("a working folder's watches could not start")]
    Start(#[source] Arc<FolderStartError>),
    /// The watch has stopped.
    #[error("the working-folder watch has stopped")]
    Stopped,
}

/// Why a folder's watches could not start; every hold and subscriber waiting on it gets it.
#[derive(Debug, thiserror::Error)]
pub enum FolderStartError {
    /// The tree's own git folder could not be read.
    #[error("the working folder's git folder could not be read")]
    GitFolder(#[source] GitError),
    /// What git ignores in the tree could not be read.
    #[error("what git ignores in the working folder could not be read")]
    IgnoredPaths(#[source] GitError),
    /// The git folder could not be watched.
    #[error("the working folder's git folder could not be watched")]
    GitFolderWatch(#[source] FileWatchError),
}

// How a folder's start ended, shared by every hold and subscriber that waits on it.
type StartOutcome = Result<(), Arc<FolderStartError>>;

/// One watch per working folder, its subscribers, and the branch write-back; `W` is the system's
/// file watch, which a test swaps for one it feeds.
pub struct WorkingFolderWatcher<W = RecommendedWatcher> {
    shared: Arc<WatcherShared>,
    backend: PhantomData<fn() -> W>,
}

// What the watcher, its holds, its subscriptions and its folders' tasks share.
struct WatcherShared {
    deps: WorkingFolderWatcherDeps,
    state: Mutex<WatcherState>,
    repository_changes: broadcast::Sender<PathBuf>,
    tree_moves: broadcast::Sender<MovedTree>,
    folder_changes: broadcast::Sender<FolderWatchChange>,
    tree_paths: broadcast::Sender<Arc<[PathBuf]>>,
    registry_paths: OnceLock<Arc<[PathBuf]>>,
    tasks: TaskTracker,
}

#[derive(Default)]
struct WatcherState {
    folders: HashMap<PathBuf, FolderEntry>,
    subscriptions: HashMap<u64, Subscription>,
    next_id: u64,
    // The watches every folder's tree watch holds together, counted against the machine's ceiling.
    held_watches: u64,
    is_stopped: bool,
    #[cfg(test)]
    tree_watch_starts: u64,
    // Raised as each slow tick's pass ends, so a test reads ticks passing instead of sleeping.
    #[cfg(test)]
    slow_ticks_ended: watch::Sender<u64>,
}

// One watched folder.
struct FolderEntry {
    // Tells this folder from a later one at the same key.
    id: u64,
    // Its holds and its subscribers.
    hold_count: usize,
    started: watch::Receiver<Option<StartOutcome>>,
    signals: Arc<FolderSignals>,
    // The watches its tree watch holds, counted in `held_watches`.
    tree_watch_count: u64,
    // How its tree is followed, once its watch started.
    mode: Option<WorkingTreeChangeMode>,
    // The daemon's tree held open here, as its task holds it, kept past a move until the folder
    // closes or is armed again, so a run's setup reads the move while its holders follow it.
    held: Option<HeldTree>,
    #[cfg(test)]
    feeds: tests::FolderFeeds,
}

// What the watcher tells a folder's task.
struct FolderSignals {
    git_added: Notify,
    raise: Notify,
    rearm: Notify,
    close: CancellationToken,
}

struct Subscription {
    session_id: SessionId,
    // The folder it is on, `None` while its session works in none.
    folder: Option<FolderKey>,
    on_change: WorkingTreeChangeListener,
}

// A folder's key and the id of the folder entry under it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FolderKey {
    key: PathBuf,
    id: u64,
}

/// Keeps one folder's watches running until it drops.
pub struct WatchHold {
    shared: Weak<WatcherShared>,
    folder: FolderKey,
}

/// Sends each change of its session's folder to its listener until it drops.
pub struct WatchSubscription {
    shared: Weak<WatcherShared>,
    subscription_id: u64,
}

impl<W: Watcher + Send + 'static> WorkingFolderWatcher<W> {
    /// A watcher running with `deps`, watching nothing until a hold or a subscription.
    pub fn new(deps: WorkingFolderWatcherDeps) -> Self {
        Self {
            shared: Arc::new(WatcherShared {
                deps,
                state: Mutex::new(WatcherState::default()),
                repository_changes: broadcast::channel(REPOSITORY_CHANGE_CAPACITY).0,
                tree_moves: broadcast::channel(TREE_MOVE_CAPACITY).0,
                folder_changes: broadcast::channel(FOLDER_CHANGE_CAPACITY).0,
                tree_paths: broadcast::channel(FOLDER_CHANGE_CAPACITY).0,
                registry_paths: OnceLock::new(),
                tasks: TaskTracker::new(),
            }),
            backend: PhantomData,
        }
    }

    /// Keeps the folder of `target` watched until the returned hold drops, once its watches have
    /// started. Fails with [`WorkingFolderError::Folder`] when the folder cannot be resolved,
    /// [`WorkingFolderError::Start`] when its watches cannot start, and
    /// [`WorkingFolderError::Stopped`] after [`stop`](Self::stop).
    pub async fn hold(&self, target: &WatchTarget) -> Result<WatchHold, WorkingFolderError> {
        let key = folder_key(&self.shared.deps.git, target.place.as_ref(), &target.folder)
            .await
            .map_err(WorkingFolderError::Folder)?;
        let (folder, started) = self.acquire(key, target)?;
        let hold = WatchHold {
            shared: Arc::downgrade(&self.shared),
            folder,
        };
        wait_for_start(started).await?;
        Ok(hold)
    }

    /// Calls `on_change` with each change of the folder `session_id` works in until the returned
    /// subscription drops, following the session when it moves; a session that works in no folder
    /// yet is followed once it is in one. Fails with `session.notFound` for a session this daemon
    /// holds no row for, and as [`hold`](Self::hold) does.
    pub async fn subscribe(
        &self,
        session_id: &SessionId,
        on_change: WorkingTreeChangeListener,
    ) -> Result<WatchSubscription, WorkingFolderError> {
        let target = self.read_target(session_id).await?;
        let subscription_id = {
            let mut state = self.shared.lock_state();
            if state.is_stopped {
                return Err(WorkingFolderError::Stopped);
            }
            let subscription_id = state.take_id();
            state.subscriptions.insert(
                subscription_id,
                Subscription {
                    session_id: *session_id,
                    folder: None,
                    on_change,
                },
            );
            subscription_id
        };
        let subscription = WatchSubscription {
            shared: Arc::downgrade(&self.shared),
            subscription_id,
        };
        if let Some(target) = target {
            let key = folder_key(&self.shared.deps.git, target.place.as_ref(), &target.folder)
                .await
                .map_err(WorkingFolderError::Folder)?;
            self.attach(subscription_id, key, &target).await?;
        }
        Ok(subscription)
    }

    /// Moves `session_id`'s subscriptions to the folder it works in now, or parks them while it
    /// works in none; run after the session moves. Fails as [`subscribe`](Self::subscribe) does.
    pub async fn follow(&self, session_id: &SessionId) -> Result<(), WorkingFolderError> {
        let target = self.read_target(session_id).await?;
        let key = match &target {
            Some(target) => Some(
                folder_key(&self.shared.deps.git, target.place.as_ref(), &target.folder)
                    .await
                    .map_err(WorkingFolderError::Folder)?,
            ),
            None => None,
        };
        let moving: Vec<u64> = self
            .shared
            .lock_state()
            .subscriptions
            .iter()
            .filter(|(_, subscription)| {
                subscription.session_id == *session_id
                    && subscription.folder.as_ref().map(|folder| &folder.key) != key.as_ref()
            })
            .map(|(subscription_id, _)| *subscription_id)
            .collect();
        for subscription_id in moving {
            match (&target, &key) {
                (Some(target), Some(key)) => {
                    self.attach(subscription_id, key.clone(), target).await?;
                }
                (None, _) | (_, None) => self.shared.park(subscription_id),
            }
        }
        Ok(())
    }

    /// Marks the folder `session_id` works in as changed for every subscriber on it, once; an
    /// allowed approval raises it, since work the person has not seen may land there. A session
    /// whose folder is not watched raises nothing. Fails as [`subscribe`](Self::subscribe) does.
    pub async fn raise_staleness(&self, session_id: &SessionId) -> Result<(), WorkingFolderError> {
        let Some(target) = self.read_target(session_id).await? else {
            return Ok(());
        };
        let key = folder_key(&self.shared.deps.git, target.place.as_ref(), &target.folder)
            .await
            .map_err(WorkingFolderError::Folder)?;
        if let Some(entry) = self.shared.lock_state().folders.get(&key) {
            entry.signals.raise.notify_one();
        }
        Ok(())
    }

    /// Watches `folder` again once a tree stands there after its root went: its git folders and
    /// what git ignores read again, the tree watched and its daemon tree held again, and its slow
    /// tick stopped once the machine's watch limit lets the tree be watched. A folder the watch
    /// does not keep, or one still watched, is left as it is. Fails with `Folder` when the folder's
    /// key cannot be resolved.
    pub async fn rearm_folder(
        &self,
        place: Option<&Place>,
        folder: &Path,
    ) -> Result<(), WorkingFolderError> {
        let key = folder_key(&self.shared.deps.git, place, folder)
            .await
            .map_err(WorkingFolderError::Folder)?;
        if let Some(entry) = self.shared.lock_state().folders.get(&key) {
            entry.signals.rearm.notify_one();
        }
        Ok(())
    }

    /// The move of the daemon's tree whose root `folder` was, read through the handle the watch
    /// holds open on it: `None` when the watch holds no tree there or the tree stands nowhere else.
    /// Fails with `Folder` when the folder's key cannot be resolved.
    pub(crate) async fn locate_held_tree(
        &self,
        place: Option<&Place>,
        folder: &Path,
    ) -> Result<Option<MovedTree>, WorkingFolderError> {
        let key = folder_key(&self.shared.deps.git, place, folder)
            .await
            .map_err(WorkingFolderError::Folder)?;
        let held = self
            .shared
            .lock_state()
            .folders
            .get(&key)
            .and_then(|entry| entry.held.clone());
        let Some(held) = held else {
            return Ok(None);
        };
        Ok(match locate_tree(&key, &held).await {
            TreeLocation::Elsewhere(moved) => Some(moved),
            TreeLocation::InPlace | TreeLocation::Gone => None,
        })
    }

    /// Paths touched beneath any held tree, before the status view merges bursts. A lag
    /// means the receiver needs a fresh walk. A slow tick names the whole tree.
    /// The first subscription declares the registry paths kept even when ignored by git.
    pub fn changed_paths(
        &self,
        registry_paths: Vec<PathBuf>,
    ) -> broadcast::Receiver<Arc<[PathBuf]>> {
        self.shared
            .registry_paths
            .get_or_init(|| registry_paths.into());
        self.shared.tree_paths.subscribe()
    }

    /// A receiver of each watched folder whose repository may have moved or gone, from now on;
    /// on a lag, every mount is to be probed, since a folder was missed.
    pub fn on_repository_change(&self) -> broadcast::Receiver<PathBuf> {
        self.shared.repository_changes.subscribe()
    }

    /// A receiver of each daemon-made tree the watch found moved to another folder, from now on;
    /// with no receiver listening, a moved tree reads as a root that went.
    pub fn on_tree_move(&self) -> broadcast::Receiver<MovedTree> {
        self.shared.tree_moves.subscribe()
    }

    /// Opens, on each call, a receiver of each watched folder's changes, its watch's start and its
    /// end, with how the watch follows each folder at that moment; a receiver that lags opens the
    /// feed again, since a change was missed. The opener holds the watch weakly.
    pub fn folder_change_feed(&self) -> OpenFolderChangeFeed {
        let shared = Arc::downgrade(&self.shared);
        Arc::new(move || {
            shared
                .upgrade()
                .map(|shared| shared.open_folder_change_feed())
        })
    }

    /// Stops every folder's watches and drops every subscription, then waits for the folders'
    /// tasks to end; a later hold or subscription fails with [`WorkingFolderError::Stopped`].
    pub async fn stop(&self) {
        let (folders, subscriptions) = {
            let mut state = self.shared.lock_state();
            state.is_stopped = true;
            state.held_watches = 0;
            (
                std::mem::take(&mut state.folders),
                std::mem::take(&mut state.subscriptions),
            )
        };
        for entry in folders.values() {
            entry.signals.close.cancel();
        }
        // Dropped outside the lock, since a listener may hold anything.
        drop(subscriptions);
        self.shared.tasks.close();
        self.shared.tasks.wait().await;
    }

    // The folder `session_id` works in now, `None` while it works in none on an attached mount.
    async fn read_target(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<WatchTarget>, WorkingFolderError> {
        let session = *session_id;
        let working = self
            .shared
            .deps
            .reads
            .read(ReadLength::Short, move |connection| {
                read_working_folder(connection, &session).map_err(WorkingFolderError::Read)
            })
            .await?;
        Ok(working
            .working_folder
            .zip(working.repository)
            .map(|(folder, repository)| WatchTarget {
                folder,
                repo_mount_id: repository.repo_mount_id,
                vcs_type: repository.vcs_type,
                place: working.place,
            }))
    }

    // Takes one hold on the folder at `key`, starting its task when none is watched there.
    fn acquire(
        &self,
        key: PathBuf,
        target: &WatchTarget,
    ) -> Result<(FolderKey, watch::Receiver<Option<StartOutcome>>), WorkingFolderError> {
        let mut state = self.shared.lock_state();
        if state.is_stopped {
            return Err(WorkingFolderError::Stopped);
        }
        if let Some(entry) = state.folders.get_mut(&key) {
            if target.vcs_type == VcsType::Git {
                entry.signals.git_added.notify_one();
            }
            entry.hold_count += 1;
            return Ok((FolderKey { key, id: entry.id }, entry.started.clone()));
        }
        let id = state.take_id();
        let (started_sender, started) = watch::channel(None);
        let signals = Arc::new(FolderSignals {
            git_added: Notify::new(),
            raise: Notify::new(),
            rearm: Notify::new(),
            close: CancellationToken::new(),
        });
        state.folders.insert(
            key.clone(),
            FolderEntry {
                id,
                hold_count: 1,
                started: started.clone(),
                signals: Arc::clone(&signals),
                tree_watch_count: 0,
                mode: None,
                held: None,
                #[cfg(test)]
                feeds: tests::FolderFeeds::default(),
            },
        );
        let folder = FolderKey { key, id };
        self.shared.tasks.spawn(folder::run_folder::<W>(
            Arc::clone(&self.shared),
            folder.clone(),
            target.clone(),
            signals,
            started_sender,
        ));
        Ok((folder, started))
    }

    // Puts the subscription on the folder at `key`, releasing the one it was on, and waits for the
    // folder's start; a failed start parks it again.
    async fn attach(
        &self,
        subscription_id: u64,
        key: PathBuf,
        target: &WatchTarget,
    ) -> Result<(), WorkingFolderError> {
        let (folder, started) = self.acquire(key, target)?;
        let previous = {
            let mut state = self.shared.lock_state();
            match state.subscriptions.get_mut(&subscription_id) {
                Some(subscription) => Ok(subscription.folder.replace(folder.clone())),
                // Detached while the folder's key was read.
                None => Err(()),
            }
        };
        match previous {
            Ok(Some(previous)) => self.shared.release(&previous),
            Ok(None) => {}
            Err(()) => {
                self.shared.release(&folder);
                return Ok(());
            }
        }
        if let Err(error) = wait_for_start(started).await {
            self.shared.park(subscription_id);
            return Err(error);
        }
        Ok(())
    }
}

/// A [`ReadWatchCeiling`] for tests, answering that no folder is too large to watch.
#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "it stands in for the machine's ceiling read, which can fail"
)]
pub(crate) fn no_ceiling() -> io::Result<Option<u64>> {
    Ok(None)
}

impl From<WorkingFolderError> for HandlerError {
    /// An unknown session refuses the call; every other failure is a fault.
    fn from(error: WorkingFolderError) -> Self {
        match error {
            WorkingFolderError::Read(WorkingFolderReadError::Refused(refusal)) => {
                Self::Refused(refusal)
            }
            other @ (WorkingFolderError::Read(WorkingFolderReadError::Database(_))
            | WorkingFolderError::Pool(_)
            | WorkingFolderError::Folder(_)
            | WorkingFolderError::Start(_)
            | WorkingFolderError::Stopped) => Self::Internal(Box::new(other)),
        }
    }
}

impl Drop for WatchHold {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.release(&self.folder);
        }
    }
}

impl Drop for WatchSubscription {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.detach(self.subscription_id);
        }
    }
}

impl WatcherShared {
    fn lock_state(&self) -> MutexGuard<'_, WatcherState> {
        lock(&self.state)
    }

    // Lets one hold on `folder` go; the last closes the folder and gives its watches back.
    fn release(&self, folder: &FolderKey) {
        let mut state = self.lock_state();
        let Some(entry) = state.folders.get_mut(&folder.key) else {
            return;
        };
        if entry.id != folder.id {
            return;
        }
        entry.hold_count -= 1;
        if entry.hold_count > 0 {
            return;
        }
        if let Some(entry) = state.folders.remove(&folder.key) {
            state.held_watches -= entry.tree_watch_count;
            entry.signals.close.cancel();
            // Sent under the lock, so no change the folder's task sends can follow it.
            self.send_folder_change(&folder.key, FolderWatchChangeKind::Unwatched);
        }
    }

    // A receiver and every started folder's mode, read under the state's lock, which every folder
    // change is sent under, so the receiver holds each change after the modes and none before.
    fn open_folder_change_feed(&self) -> FolderChangeFeed {
        let state = self.lock_state();
        let changes = self.folder_changes.subscribe();
        let modes = state
            .folders
            .iter()
            .filter_map(|(key, entry)| entry.mode.map(|mode| (key.clone(), mode)))
            .collect();
        FolderChangeFeed { modes, changes }
    }

    fn send_changed_paths(&self, paths: &[PathBuf]) {
        if self.tree_paths.receiver_count() > 0 && self.tree_paths.send(Arc::from(paths)).is_err() {
            tracing::debug!("the last registry stopped listening for working folder changes");
        }
    }

    // Tells the folder-change receivers of `kind` at the folder `key`; its callers hold the
    // state's lock, which orders a folder's changes before its end.
    fn send_folder_change(&self, key: &Path, kind: FolderWatchChangeKind) {
        let change = FolderWatchChange {
            key: key.to_path_buf(),
            kind,
        };
        // No receiver is listening when nothing keeps what it read of a folder.
        if self.folder_changes.send(change).is_err() {
            tracing::debug!("a working folder changed with no receiver listening");
        }
    }

    // Moves the subscription off its folder, keeping it until its session is followed again.
    fn park(&self, subscription_id: u64) {
        let previous = self
            .lock_state()
            .subscriptions
            .get_mut(&subscription_id)
            .and_then(|subscription| subscription.folder.take());
        if let Some(previous) = previous {
            self.release(&previous);
        }
    }

    // Drops the subscription and its hold on its folder.
    fn detach(&self, subscription_id: u64) {
        let removed = self.lock_state().subscriptions.remove(&subscription_id);
        if let Some(folder) = removed.and_then(|subscription| subscription.folder) {
            self.release(&folder);
        }
    }
}

impl WatcherState {
    fn take_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

// Waits for a folder's start to end, answering its failure.
async fn wait_for_start(
    mut started: watch::Receiver<Option<StartOutcome>>,
) -> Result<(), WorkingFolderError> {
    let outcome = started
        .wait_for(Option::is_some)
        .await
        // The task dropped its sender unanswered: the folder was closed by the stop.
        .map_err(|_closed| WorkingFolderError::Stopped)?
        .clone();
    match outcome {
        Some(Ok(())) => Ok(()),
        Some(Err(failure)) => Err(WorkingFolderError::Start(failure)),
        None => Err(WorkingFolderError::Stopped),
    }
}

#[cfg(test)]
mod tests;
