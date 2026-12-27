//! The working-folder watch: tells each subscriber on a folder when the tree there changed, and
//! writes a branch changed outside the app back to every session standing in the folder.
//!
//! - Project watches use [`folder_key`] and run from the first hold or subscriber to the last.
//!   Managed subscriptions share the chat write watch, even in a sleeping distribution.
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
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool};
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::{Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use self::held_tree::{HeldTree, TreeLocation, locate_tree};
use self::subscription::Subscription;
use crate::file_watch::FileWatchError;
use crate::file_watch::wsl::HeldDirectory;
use crate::folder::canonical_path::folder_key;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::event_emitter::WorktreeEventEmitter;
use crate::git::worktree::occupancy::MountOccupancyReader;
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::working_folder::WorkingFolderReadError;

mod branch_write_back;
mod folder;
mod held_tree;
pub(crate) mod ignored_paths;
mod merged;
mod settlements;
pub(crate) mod slow_tick;
mod subscription;
mod tree_state;

pub use settlements::CommitOwner;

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

/// One watch per working folder and mount, its subscribers, and the branch write-back.
/// Tests substitute a file watch for the system watcher `W`.
pub struct WorkingFolderWatcher<W = RecommendedWatcher> {
    shared: Arc<WatcherShared>,
    backend: PhantomData<fn() -> W>,
}

// What the watcher, its holds, its subscriptions and its folders' tasks share.
struct WatcherShared {
    commit_owner: OnceLock<CommitOwner>,
    deps: WorkingFolderWatcherDeps,
    // A move and a new subscription must finish attaching in session order.
    attachments: KeyedLock<SessionId>,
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
    folders: HashMap<PathBuf, WatchedRoot>,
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

// A detached mount can still be releasing a hold or completing a lookup as a new mount
// takes the same path. Neither may displace the other one's watches or branch updates.
#[derive(Default)]
struct WatchedRoot {
    mounts: HashMap<RepoMountId, FolderEntry>,
}

// One watched folder on one mount.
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
    git_attached: Notify,
    raise: Notify,
    rearm: Notify,
    close: CancellationToken,
}

// A folder's key and the id of the folder entry under it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FolderKey {
    key: PathBuf,
    repo_mount_id: RepoMountId,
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

impl WatchHold {
    /// A replacement mount at the same path needs its own watch and branch updates.
    pub fn belongs_to(&self, mount: RepoMountId) -> bool {
        self.folder.repo_mount_id == mount
            && self
                .shared
                .upgrade()
                .is_some_and(|shared| shared.lock_state().entry(&self.folder).is_some())
    }
}

impl<W: Watcher + Send + 'static> WorkingFolderWatcher<W> {
    /// A watcher running with `deps`, watching nothing until a hold or a subscription.
    pub fn new(deps: WorkingFolderWatcherDeps) -> Self {
        Self {
            shared: Arc::new(WatcherShared {
                commit_owner: OnceLock::new(),
                deps,
                attachments: KeyedLock::new(),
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

    /// Install the session service's run ownership check before the first folder opens.
    pub fn observe_git(&self, owner: CommitOwner) {
        self.shared
            .commit_owner
            .set(owner)
            .expect("one run owner per folder watcher");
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
        if let Some(root) = self.shared.lock_state().folders.get(&key) {
            for entry in root.mounts.values() {
                entry.signals.rearm.notify_one();
            }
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
        repo_mount_id: RepoMountId,
        tree: WorktreeId,
        registration: &TreeRegistration,
    ) -> Result<Option<MovedTree>, WorkingFolderError> {
        let key = folder_key(&self.shared.deps.git, place, folder)
            .await
            .map_err(WorkingFolderError::Folder)?;
        let held = self.shared.lock_state().folders.get(&key).and_then(|root| {
            root.mounts
                .values()
                .filter_map(|entry| entry.held.as_ref())
                .find(|held| held.belongs_to(place, folder, repo_mount_id, tree, registration))
                .cloned()
        });
        let Some(held) = held else {
            return Ok(None);
        };
        Ok(match locate_tree(&key, &held).await {
            TreeLocation::Elsewhere(moved) => Some(moved),
            TreeLocation::InPlace | TreeLocation::Gone => None,
        })
    }

    /// Pins the original checkout across the move, including a Git rewrite
    /// of both linking files. Fails if the old watch key cannot be resolved.
    pub(crate) async fn move_proof(
        &self,
        moved: &MovedTree,
        owner: &TreeRegistration,
    ) -> io::Result<Option<Arc<HeldDirectory>>> {
        if !owner.needs_handle() {
            return Ok(None);
        }
        let key = folder_key(&self.shared.deps.git, moved.place.as_ref(), &moved.old_root).await?;
        Ok(self.shared.lock_state().folders.get(&key).and_then(|root| {
            root.mounts
                .values()
                .filter_map(|entry| entry.held.as_ref())
                .find_map(|held| held.proof(moved, owner))
        }))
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
        for entry in folders.values().flat_map(|root| root.mounts.values()) {
            entry.signals.close.cancel();
        }
        // Dropped outside the lock, since a listener may hold anything.
        drop(subscriptions);
        self.shared.tasks.close();
        self.shared.tasks.wait().await;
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
        let repo_mount_id = target.repo_mount_id;
        if let Some(entry) = state
            .folders
            .get_mut(&key)
            .and_then(|root| root.mounts.get_mut(&repo_mount_id))
        {
            if target.vcs_type == VcsType::Git {
                entry.signals.git_attached.notify_one();
            }
            entry.hold_count += 1;
            let folder = FolderKey {
                key,
                repo_mount_id,
                id: entry.id,
            };
            return Ok((folder, entry.started.clone()));
        }
        let id = state.take_id();
        let (started_sender, started) = watch::channel(None);
        let signals = Arc::new(FolderSignals {
            git_attached: Notify::new(),
            raise: Notify::new(),
            rearm: Notify::new(),
            close: CancellationToken::new(),
        });
        state.folders.entry(key.clone()).or_default().mounts.insert(
            repo_mount_id,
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
        let folder = FolderKey {
            key,
            repo_mount_id,
            id,
        };
        self.shared.tasks.spawn(folder::run_folder::<W>(
            Arc::clone(&self.shared),
            folder.clone(),
            target.clone(),
            signals,
            started_sender,
        ));
        Ok((folder, started))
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
        let Some(entry) = state.entry_mut(folder) else {
            return;
        };
        entry.hold_count -= 1;
        if entry.hold_count > 0 {
            return;
        }
        let root = state
            .folders
            .get_mut(&folder.key)
            .expect("the hold has a root");
        let entry = root
            .mounts
            .remove(&folder.repo_mount_id)
            .expect("the hold has a mount");
        entry.signals.close.cancel();
        if root.mounts.is_empty() {
            state.folders.remove(&folder.key);
        }
        state.held_watches -= entry.tree_watch_count;
        self.publish_root(&state, &folder.key);
    }

    // Path-only readers retain a live watch until the last started mount releases or parks it.
    fn publish_root(&self, state: &WatcherState, key: &Path) {
        let mode = state.folders.get(key).and_then(WatchedRoot::mode);
        self.send_folder_change(
            key,
            mode.map_or(FolderWatchChangeKind::Unwatched, |mode| {
                FolderWatchChangeKind::Changed { mode }
            }),
        );
    }

    // A receiver and every started folder's mode, read under the state's lock, which every folder
    // change is sent under, so the receiver holds each change after the modes and none before.
    fn open_folder_change_feed(&self) -> FolderChangeFeed {
        let state = self.lock_state();
        let changes = self.folder_changes.subscribe();
        let modes = state
            .folders
            .iter()
            .filter_map(|(key, root)| root.mode().map(|mode| (key.clone(), mode)))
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
}

impl WatcherState {
    fn entry(&self, folder: &FolderKey) -> Option<&FolderEntry> {
        self.folders
            .get(&folder.key)?
            .mounts
            .get(&folder.repo_mount_id)
            .filter(|entry| entry.id == folder.id)
    }

    fn entry_mut(&mut self, folder: &FolderKey) -> Option<&mut FolderEntry> {
        self.folders
            .get_mut(&folder.key)?
            .mounts
            .get_mut(&folder.repo_mount_id)
            .filter(|entry| entry.id == folder.id)
    }

    fn take_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

impl WatchedRoot {
    // A path-only listing may be kept only when every running watch is immediate.
    fn mode(&self) -> Option<WorkingTreeChangeMode> {
        let mut result = None;
        for mode in self.mounts.values().filter_map(|entry| entry.mode) {
            if mode == WorkingTreeChangeMode::SlowTick {
                return Some(mode);
            }
            result = Some(mode);
        }
        result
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
