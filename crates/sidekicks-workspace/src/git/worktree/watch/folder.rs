//! One watched folder's task: it starts the folder's watches, picks the tree's mode (a watch, or
//! the slow tick where the machine's watch limit has no room), reads every notice, tick and raise
//! one at a time, sends one change per burst, writes a changed branch back and moves the folder's
//! worktree `-> dirty` or back to `ready` before the change goes out and `-> merged` or back from
//! it after. The
//! folder-change receivers hear each change, the watch's start and each fall to the slow tick, with
//! the mode. The daemon's own tree here is held open, and once its root goes, a tree found in
//! another folder is sent on to be followed there, unannounced; a tree standing here again is
//! watched again.

use std::collections::HashSet;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use notify::Watcher;
use sidekicks_contracts::repo::git_reads::WorkingTreeChangeMode;
use sidekicks_std::scheduler::{JobCondition, ScheduledJobHandle};
use tokio::sync::{Notify, watch};

use sidekicks_contracts::repo::mount::VcsType;

use super::branch_write_back::BranchWriteBack;
use super::held_tree::{HeldTree, TreeWhereabouts, follow_tree, hold_tree};
use super::ignored_paths::{
    IGNORE_FILE_NAME, IgnoredPaths, TreeCoverage, is_git_pointer, may_move_head, read_ignored_paths,
};
use super::merged::MergedCheck;
use super::slow_tick::{StatusEntry, read_status_digest};
use super::tree_state::{CleanTree, StandingTree, check_merged_back, check_uncommitted_work};
use super::{
    FolderKey, FolderSignals, FolderStartError, StartOutcome, WatchTarget, WatcherShared,
    WatcherState,
};
use crate::file_watch::{
    FileWatchError, FileWatchNotice,
    wsl::{Observe, ObservedFolders},
};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitError, read_git_common_folder};
use crate::git::worktree::reads::read_tree_git_folder;
use crate::wsl::{EntryKind, entry_kind};

/// Runs the folder `folder` of `target` until `signals.close` is canceled: starts its watches,
/// answers `started` once they run and the branch was first checked, then reads them.
pub(super) async fn run_folder<W: Watcher + Send + 'static>(
    shared: Arc<WatcherShared>,
    folder: FolderKey,
    target: WatchTarget,
    signals: Arc<FolderSignals>,
    started: watch::Sender<Option<StartOutcome>>,
) {
    let close = signals.close.clone();
    let mut watched = WatchedFolder::<W> {
        shared,
        folder,
        target,
        signals,
        coverage: None,
        tree_watch: TreeWatch::Off,
        git_watch: None,
        git_folders: Vec::new(),
        tick: None,
        mode: WorkingTreeChangeMode::Watch,
        branch: BranchWriteBack::default(),
        is_raise_pending: false,
        merged: MergedCheck::default(),
        is_merged_check_due: false,
        ignored_read: None,
        is_ignored_read_due: false,
        held: None,
    };
    let outcome = tokio::select! {
        biased;
        () = close.cancelled() => return,
        outcome = watched.start() => outcome,
    };
    let (outcome, clean) = match outcome {
        Ok(clean) => (Ok(()), clean),
        Err(error) => (Err(error), None),
    };
    let has_started = outcome.is_ok();
    if has_started {
        watched.announce_mode(&mut watched.shared.lock_state());
    }
    // Following subscribers use this mode as soon as they receive the start result.
    started.send_replace(Some(outcome.map_err(Arc::new)));
    if has_started {
        tokio::select! {
            biased;
            () = close.cancelled() => {}
            () = watched.watch(clean) => {}
        }
    }
}

// A read of what git ignores, under way.
type IgnoredRead = BoxFuture<'static, Result<HashSet<Vec<u8>>, GitError>>;

// One folder's watches and what its task keeps.
struct WatchedFolder<W> {
    shared: Arc<WatcherShared>,
    folder: FolderKey,
    target: WatchTarget,
    signals: Arc<FolderSignals>,
    coverage: Option<(IgnoredPaths, TreeCoverage)>,
    tree_watch: TreeWatch<W>,
    git_watch: Option<ObservedFolders<W>>,
    // A linked tree can have both a private and a shared git folder.
    git_folders: Vec<PathBuf>,
    tick: Option<SlowTick>,
    mode: WorkingTreeChangeMode,
    branch: BranchWriteBack,
    // A change waits to be sent once no notice is ready.
    is_raise_pending: bool,
    // What the merged checks keep, and whether the git folder changed since the last one.
    merged: MergedCheck,
    is_merged_check_due: bool,
    // Reads of what git ignores run one at a time; one more is due when a change asked meanwhile.
    ignored_read: Option<IgnoredRead>,
    is_ignored_read_due: bool,
    // The daemon's own tree here, held open while it may be followed.
    held: Option<HeldTree>,
}

// The tree's own watch.
enum TreeWatch<W> {
    Off,
    // Watching the tree; boxed, since a watch is far larger than the other states.
    On(Box<ObservedFolders<W>>),
    // Stopped because the tree's root went, moved or not, so a tree standing here again is
    // watched again.
    RootGone,
}

impl<W> TreeWatch<W> {
    fn watch(&self) -> Option<&ObservedFolders<W>> {
        match self {
            Self::On(watch) => Some(&**watch),
            Self::Off | Self::RootGone => None,
        }
    }

    fn watch_mut(&mut self) -> Option<&mut ObservedFolders<W>> {
        match self {
            Self::On(watch) => Some(&mut **watch),
            Self::Off | Self::RootGone => None,
        }
    }
}

// The slow tick: the scheduler's job, which only wakes the task, and the last reading compared.
struct SlowTick {
    job: Option<ScheduledJobHandle>,
    due: Arc<Notify>,
    last_failed: bool,
    // A failed initial read leaves the baseline absent until the first successful tick.
    last_digest: Option<Vec<StatusEntry>>,
}

impl Drop for SlowTick {
    fn drop(&mut self) {
        // The last hold can disappear while the watch is still starting.
        if let Some(job) = self.job.take() {
            job.cancel();
        }
    }
}

// What woke the task.
enum FolderEvent {
    Tree(Option<FileWatchNotice>),
    GitFolder(Option<FileWatchNotice>),
    GitAttached,
    Raise,
    Rearm,
    Tick,
    IgnoredRead(Result<HashSet<Vec<u8>>, GitError>),
    Flush,
}

// What the count of the tree's watches allowed.
enum WatchTake {
    Taken,
    OverCeiling,
    Closed,
}

impl<W: Watcher + Send + 'static> WatchedFolder<W> {
    // Check the branch and work once to cover the gap before the watch was listening.
    async fn start(&mut self) -> Result<Option<CleanTree>, FolderStartError> {
        if self.target.vcs_type == VcsType::None {
            self.coverage = Some((IgnoredPaths::default(), TreeCoverage::plain()));
            self.start_tree_watch().await;
            self.check_branch().await;
            // Close the gap between the mount read and the watch's first notice.
            match entry_kind(
                &self.shared.deps.git,
                self.target.place.as_ref(),
                &crate::wsl::join(
                    self.target.place.as_ref(),
                    &self.target.folder,
                    GIT_ENTRY_NAME,
                ),
            )
            .await
            {
                Ok(None) => {}
                Ok(Some(_)) => self.announce_repository_change(),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a plain project's .git entry could not be checked"
                    );
                    self.announce_repository_change();
                }
            }
            return Ok(None);
        }
        let git = &self.shared.deps.git;
        let place = self.target.place.as_ref();
        let key = self.target.folder.clone();
        let git_folder = read_tree_git_folder(git, place, &key)
            .await
            .map_err(FolderStartError::GitFolder)?;
        let common_folder = read_git_common_folder(git, place, &key, None)
            .await
            .map_err(FolderStartError::GitFolder)?;
        // The tree's own git folder first, since a changed path is read against the first root
        // holding it and a linked tree's record sits inside the common folder.
        let mut git_folders = vec![git_folder];
        if !git_folders.contains(&common_folder) {
            git_folders.push(common_folder);
        }
        let held = hold_tree(&self.shared, &self.target, &key).await;
        let ignored_read = read_ignored_paths(git, place, &key).await;
        // Shared once the reads that borrow the folder's git and place are done, and before a
        // failed read ends the start, so a slow tick can still follow the tree.
        self.share_held(held);
        let git = &self.shared.deps.git;
        let place = self.target.place.as_ref();
        let ignored = IgnoredPaths::default();
        ignored.replace(ignored_read.map_err(FolderStartError::IgnoredPaths)?);
        let is_linked_tree = match entry_kind(
            git,
            place,
            &crate::wsl::join(place, &key, GIT_ENTRY_NAME),
        )
        .await
        {
            Ok(kind) => matches!(kind, Some(EntryKind::File)),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder's .git could not be read, so it is left out of the tree's \
                     watch"
                );
                false
            }
        };
        let (git_watch, git_feed) =
            ObservedFolders::<W>::start(git.spawner(), place, Observe::Git(git_folders.clone()))
                .await
                .map_err(FolderStartError::GitFolderWatch)?;
        self.git_folders = git_folders;
        #[cfg(test)]
        self.with_entry(|entry| entry.feeds.git_folder = git_feed);
        #[cfg(not(test))]
        drop(git_feed);
        self.git_watch = Some(git_watch);
        let coverage = TreeCoverage::new(ignored.clone(), is_linked_tree, &self.shared);
        self.coverage = Some((ignored, coverage));
        self.start_tree_watch().await;
        self.check_branch().await;
        Ok(self.check_uncommitted_work().await)
    }

    // Checks the merged state of the clean tree the start read, then reads the watches,
    // ticks and raises one at a time until the folder is closed; a change is sent only once no
    // notice is ready, so a burst reaches each subscriber once.
    async fn watch(&mut self, clean: Option<CleanTree>) {
        if let Some(clean) = clean {
            self.check_merged_back(&clean.tree).await;
        }
        loop {
            let event = tokio::select! {
                biased;
                notice = next_notice(self.tree_watch.watch_mut()) => FolderEvent::Tree(notice),
                notice = next_notice(self.git_watch.as_mut()) => FolderEvent::GitFolder(notice),
                () = self.signals.git_attached.notified() => FolderEvent::GitAttached,
                () = self.signals.raise.notified() => FolderEvent::Raise,
                () = self.signals.rearm.notified() => FolderEvent::Rearm,
                // A pending change goes out before the next tick is taken; its wake-up waits.
                () = tick_due(self.tick.as_ref()), if !self.is_raise_pending => FolderEvent::Tick,
                read = ignored_read_done(&mut self.ignored_read) => FolderEvent::IgnoredRead(read),
                () = std::future::ready(()), if self.is_raise_pending => FolderEvent::Flush,
            };
            match event {
                FolderEvent::Tree(notice) => self.take_tree_notice(notice).await,
                FolderEvent::GitFolder(notice) => self.take_git_folder_notice(notice).await,
                FolderEvent::GitAttached => {
                    // The branch may be unchanged while the session is new.
                    // Reuse this task but include every current occupant.
                    self.branch = BranchWriteBack::default();
                    if self.target.vcs_type == VcsType::None {
                        self.target.vcs_type = VcsType::Git;
                        self.stop_tree_watch();
                        self.rearm().await;
                    } else {
                        self.check_branch().await;
                    }
                }
                FolderEvent::Raise => self.is_raise_pending = true,
                FolderEvent::Rearm => self.rearm().await,
                FolderEvent::Tick => {
                    self.shared
                        .send_changed_paths(std::slice::from_ref(&self.folder.key));
                    self.take_tick().await;
                }
                FolderEvent::IgnoredRead(read) => self.take_ignored_read(read).await,
                FolderEvent::Flush => {
                    if matches!(self.tree_watch, TreeWatch::RootGone) {
                        self.send_change();
                        continue;
                    }
                    let clean = self.check_uncommitted_work().await;
                    self.send_change();
                    // A tree clean again may have merged back while it was dirty.
                    let is_merged_check_due = std::mem::take(&mut self.is_merged_check_due);
                    if let Some(clean) = clean
                        && (is_merged_check_due || clean.is_cleaned)
                    {
                        self.check_merged_back(&clean.tree).await;
                    }
                }
            }
        }
    }

    async fn take_tree_notice(&mut self, notice: Option<FileWatchNotice>) {
        match notice {
            Some(FileWatchNotice::Changed(paths)) => self.take_tree_changes(paths).await,
            Some(FileWatchNotice::Incomplete) => {
                tracing::warn!("Watch limit reached, checking this folder on the slow tick");
                self.fall_back_to_slow_tick().await;
                self.is_raise_pending = true;
            }
            Some(FileWatchNotice::Failed(error)) => {
                self.is_raise_pending = true;
                let is_root_gone = matches!(error, FileWatchError::RootRemoved { .. });
                // A moved tree's holders follow it to the new root.
                if is_root_gone && self.follow_held_tree().await {
                    self.park_moved_tree();
                    return;
                }
                self.announce_repository_change();
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder's watch failed, so it is checked on a slow tick"
                );
                self.fall_back_to_slow_tick().await;
                if is_root_gone {
                    self.tree_watch = TreeWatch::RootGone;
                }
            }
            None => {
                self.fall_back_to_slow_tick().await;
                self.is_raise_pending = true;
            }
        }
    }

    // A new folder can change what git ignores.
    async fn take_tree_changes(&mut self, paths: Vec<PathBuf>) {
        self.shared.send_changed_paths(&paths);
        let Some(root) = self
            .tree_watch
            .watch()
            .and_then(|watch| watch.roots().first().cloned())
        else {
            return;
        };
        let mut is_ignore_read_due = false;
        let mut changed = Vec::with_capacity(paths.len());
        for path in paths {
            let Ok(relative_path) = path.strip_prefix(&root) else {
                continue;
            };
            if is_git_pointer(relative_path)
                || self.target.vcs_type == VcsType::None
                    && relative_path.starts_with(GIT_ENTRY_NAME)
            {
                self.announce_repository_change();
                continue;
            }
            is_ignore_read_due |= relative_path.file_name() == Some(IGNORE_FILE_NAME.as_ref());
            changed.push(path);
        }
        if changed.is_empty() {
            return;
        }
        self.is_raise_pending = true;
        if self.target.vcs_type == VcsType::None {
            return;
        }
        if !is_ignore_read_due {
            is_ignore_read_due = crate::file_watch::wsl::contains_folder(
                self.shared.deps.git.spawner(),
                self.target.place.as_ref(),
                changed,
            )
            .await;
        }
        if is_ignore_read_due {
            self.read_ignored_again();
        }
    }

    // A change that may move the tree's own HEAD checks the branch before the change goes out; an
    // index, config or ref change is a change.
    async fn take_git_folder_notice(&mut self, notice: Option<FileWatchNotice>) {
        if !matches!(notice, Some(FileWatchNotice::Changed(_))) {
            self.is_raise_pending = true;
        }
        match notice {
            Some(FileWatchNotice::Changed(paths)) => {
                let own_git_folder = self
                    .git_watch
                    .as_ref()
                    .and_then(|watch| watch.roots().first().cloned());
                let is_branch_check_due = own_git_folder.is_some_and(|own_git_folder| {
                    paths
                        .iter()
                        .any(|path| path.strip_prefix(&own_git_folder).is_ok_and(may_move_head))
                });
                if is_branch_check_due {
                    self.check_branch().await;
                }
                self.is_raise_pending |= !paths.is_empty();
                self.is_merged_check_due |= !paths.is_empty();
            }
            Some(FileWatchNotice::Incomplete) => tracing::warn!(
                "the machine's watch limit refused a working folder's git folder watch; it is \
                 watched again once there is room"
            ),
            Some(FileWatchNotice::Failed(error)) => {
                self.announce_repository_change();
                if !matches!(error, FileWatchError::RootRemoved { .. }) {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a working folder's git folder stopped being watched, so a branch changed \
                         there is not written back until the folder is watched again"
                    );
                }
                self.git_watch = None;
            }
            None => self.git_watch = None,
        }
    }

    async fn status(shared: &WatcherShared, target: &WatchTarget) -> Option<Vec<StatusEntry>> {
        match read_status_digest(
            target.vcs_type,
            &shared.deps.git,
            target.place.as_ref(),
            &target.folder,
        )
        .await
        {
            Ok(digest) => Some(digest),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder could not be read on the slow tick"
                );
                None
            }
        }
    }

    // Compare against the baseline taken at watch startup or the most recent successful tick.
    async fn take_tick(&mut self) {
        match Self::status(&self.shared, &self.target).await {
            Some(digest) => {
                if self.target.vcs_type == VcsType::None {
                    let entry = crate::wsl::join(
                        self.target.place.as_ref(),
                        &self.target.folder,
                        GIT_ENTRY_NAME,
                    );
                    if digest
                        .binary_search_by(|(path, _)| path.cmp(&entry))
                        .is_ok()
                    {
                        self.announce_repository_change();
                    }
                }
                let tick = self
                    .tick
                    .as_mut()
                    .expect("a tick is taken only while the folder has its slow tick");
                let has_changed = tick
                    .last_digest
                    .as_ref()
                    .is_some_and(|last| *last != digest);
                tick.last_digest = Some(digest);
                self.is_raise_pending |= has_changed || tick.last_failed;
                tick.last_failed = false;
                // A tree stands again where the root went, put back by hand or made again.
                if matches!(self.tree_watch, TreeWatch::RootGone) {
                    self.rearm().await;
                }
            }
            // A tree moved away fails the read at its old folder.
            None => {
                if self.follow_held_tree().await {
                    self.park_moved_tree();
                } else if let Some(tick) = &mut self.tick {
                    self.is_raise_pending |= !tick.last_failed;
                    tick.last_failed = true;
                }
            }
        }
        #[cfg(test)]
        self.shared
            .lock_state()
            .slow_ticks_ended
            .send_modify(|ended| *ended += 1);
    }

    // A changed set restarts a running tree watch, which on a machine that watches one folder at a
    // time arms only what its walk keeps, and raises once for what the restart may miss.
    async fn take_ignored_read(&mut self, read: Result<HashSet<Vec<u8>>, GitError>) {
        match read {
            Ok(paths) => {
                let is_changed = self
                    .coverage
                    .as_ref()
                    .is_some_and(|(ignored, _)| ignored.replace(paths));
                if is_changed && matches!(self.tree_watch, TreeWatch::On(_)) {
                    self.stop_tree_watch();
                    self.start_tree_watch().await;
                    self.is_raise_pending = true;
                }
            }
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "what git ignores in a working folder could not be read again, so changes there \
                 still count"
            ),
        }
        if self.is_ignored_read_due {
            self.is_ignored_read_due = false;
            self.read_ignored_again();
        }
    }

    fn read_ignored_again(&mut self) {
        if self.ignored_read.is_some() {
            self.is_ignored_read_due = true;
            return;
        }
        let git = self.shared.deps.git.clone();
        let place = self.target.place.clone();
        let folder = self.target.folder.clone();
        self.ignored_read =
            Some(async move { read_ignored_paths(&git, place.as_ref(), &folder).await }.boxed());
    }

    // Watches the tree when its folders fit what is left of the machine's watch limit, else ticks.
    async fn start_tree_watch(&mut self) {
        let Some((_, coverage)) = self.coverage.clone() else {
            return;
        };
        let spawner = self.shared.deps.git.spawner();
        let place = self.target.place.as_ref();
        let observation = Observe::Tree {
            root: self.target.folder.clone(),
            coverage,
        };
        let take = match observation
            .cost(
                spawner,
                place,
                self.git_folders.clone(),
                self.shared.deps.read_watch_ceiling,
            )
            .await
        {
            Ok(None) => WatchTake::Taken,
            Ok(Some((ceiling, count))) => self.take_watches(count, ceiling),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "could not count folder watches, using the slow tick"
                );
                WatchTake::OverCeiling
            }
        };
        match take {
            WatchTake::Taken => {}
            WatchTake::OverCeiling => {
                self.tree_watch = TreeWatch::Off;
                self.start_slow_tick().await;
                return;
            }
            WatchTake::Closed => return,
        }
        match ObservedFolders::<W>::start(spawner, place, observation).await {
            Ok((tree_watch, tree_feed)) => {
                #[cfg(test)]
                {
                    self.with_entry(|entry| entry.feeds.tree = tree_feed);
                    self.shared.lock_state().tree_watch_starts += 1;
                }
                #[cfg(not(test))]
                drop(tree_feed);
                self.tree_watch = TreeWatch::On(Box::new(tree_watch));
                self.mode = WorkingTreeChangeMode::Watch;
            }
            Err(error) => {
                self.give_back_watches();
                if matches!(
                    error,
                    FileWatchError::RootUnresolved { .. } | FileWatchError::RootRemoved { .. }
                ) {
                    self.tree_watch = TreeWatch::RootGone;
                    self.announce_repository_change();
                } else {
                    self.tree_watch = TreeWatch::Off;
                }
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder could not be watched, so it is checked on a slow tick"
                );
                self.start_slow_tick().await;
            }
        }
    }

    // Checks the count against the ceiling and takes it in one step under the watcher's lock, so
    // two folders starting together never both take what is left.
    fn take_watches(&self, count: u64, ceiling: u64) -> WatchTake {
        let mut state = self.shared.lock_state();
        let held = state.held_watches;
        let Some(entry) = state.entry_mut(&self.folder) else {
            return WatchTake::Closed;
        };
        if held.saturating_add(count) > ceiling {
            return WatchTake::OverCeiling;
        }
        entry.tree_watch_count = count;
        state.held_watches = held + count;
        WatchTake::Taken
    }

    // Gives the tree watch's count back, when the folder is still open; a closed one gave it back.
    fn give_back_watches(&self) {
        let mut state = self.shared.lock_state();
        let Some(entry) = state.entry_mut(&self.folder) else {
            return;
        };
        let count = std::mem::take(&mut entry.tree_watch_count);
        state.held_watches -= count;
    }

    fn stop_tree_watch(&mut self) {
        self.tree_watch = TreeWatch::Off;
        self.give_back_watches();
    }

    // Leave the old handle available to the move follower. No watch covers this path now.
    fn park_moved_tree(&mut self) {
        self.stop_tree_watch();
        self.tree_watch = TreeWatch::RootGone;
        self.git_watch = None;
        self.tick = None;
        self.ignored_read = None;
        self.is_raise_pending = true;
    }

    // Drops the tree watch and its count, and ticks instead, until a tree standing here again after
    // its root went is watched again.
    async fn fall_back_to_slow_tick(&mut self) {
        self.stop_tree_watch();
        self.start_slow_tick().await;
    }

    async fn start_slow_tick(&mut self) {
        if self.mode == WorkingTreeChangeMode::Watch {
            self.mode = WorkingTreeChangeMode::SlowTick;
            // A change the slow tick finds reaches its receivers minutes late, so they hear now.
            self.announce_mode(&mut self.shared.lock_state());
        }
        if self.tick.is_some() {
            return;
        }
        // Start from what the reader can see now. A first tick taken minutes later may
        // already contain a new file, even when nothing else ever changes.
        let last_digest = Self::status(&self.shared, &self.target).await;
        let due = Arc::new(Notify::new());
        let waking = Arc::clone(&due);
        let interval: Duration = self.shared.deps.slow_tick_interval;
        // The job only wakes the task, so a slow `git status` holds no other job.
        let job = self.shared.deps.scheduler.schedule_repeating(
            "working folder slow tick",
            JobCondition::Always,
            interval,
            interval,
            move |_stop| {
                waking.notify_one();
                async { Ok(()) }.boxed()
            },
        );
        let job = match job {
            Ok(job) => Some(job),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder's slow tick could not be scheduled, so its changes are not \
                     told"
                );
                None
            }
        };
        self.tick = Some(SlowTick {
            job,
            due,
            last_failed: last_digest.is_none(),
            last_digest,
        });
    }

    // Starts the folder's watches again once a tree stands here after its root went, as its start
    // does, and stops its slow tick once the tree is watched; a folder still watched is left alone.
    // A start that fails keeps the folder on its slow tick.
    async fn rearm(&mut self) {
        if matches!(self.tree_watch, TreeWatch::On(_)) {
            return;
        }
        // A moved tree's copy points at its new folder; the start holds what stands here, if any.
        self.share_held(None);
        let mode = self.mode;
        self.git_watch = None;
        match self.start().await {
            Ok(clean) => {
                if matches!(self.tree_watch, TreeWatch::On(_)) {
                    self.tick = None;
                    if mode == WorkingTreeChangeMode::SlowTick {
                        self.announce_mode(&mut self.shared.lock_state());
                    }
                }
                if let Some(clean) = clean {
                    self.check_merged_back(&clean.tree).await;
                }
                // What changed while nothing watched reaches the subscribers once.
                self.is_raise_pending = true;
            }
            Err(error) => {
                // No tree stands here after all, so the repository there may have gone.
                self.announce_repository_change();
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a working folder's tree could not be watched again, so it is checked on a \
                     slow tick"
                );
                self.start_slow_tick().await;
            }
        }
    }

    // Sends the held tree on to be followed where its root went, and answers whether it moved.
    // The task lets its own copy go once the tree moved or went, so it sends no move twice. The
    // entry keeps a moved tree's copy, so a run's setup reads the move for the whole hand-off,
    // until the folder closes or a re-arm holds what stands here; a gone tree's goes with the
    // task's.
    async fn follow_held_tree(&mut self) -> bool {
        let Some(held) = &self.held else {
            return false;
        };
        match follow_tree(&self.shared, &self.folder.key, held).await {
            TreeWhereabouts::InPlace => false,
            TreeWhereabouts::Moved => {
                self.held = None;
                true
            }
            TreeWhereabouts::Gone => {
                self.share_held(None);
                false
            }
        }
    }

    // Keeps `held` as the folder's tree, its copy in the folder's entry for a run's setup to read.
    fn share_held(&mut self, held: Option<HeldTree>) {
        self.with_entry(|entry| entry.held.clone_from(&held));
        self.held = held;
    }

    async fn check_branch(&mut self) {
        self.branch
            .check(&self.shared, &self.folder.key, &self.target)
            .await;
    }

    async fn check_uncommitted_work(&mut self) -> Option<CleanTree> {
        if self.target.vcs_type == VcsType::None {
            return None;
        }
        check_uncommitted_work(&self.shared, &self.target.folder, &self.target).await
    }

    async fn check_merged_back(&mut self, tree: &StandingTree) {
        check_merged_back(
            &self.shared,
            &self.target.folder,
            &self.target,
            &mut self.merged,
            tree,
        )
        .await;
    }

    // Sends one change to each subscriber on the folder and to the folder-change receivers.
    fn send_change(&mut self) {
        self.is_raise_pending = false;
        let listeners = {
            let mut state = self.shared.lock_state();
            if !self.announce_mode(&mut state) {
                return;
            }
            state.project_listeners(&self.folder)
        };
        listeners.send(self.mode);
    }

    // Record how this tree is followed. A released folder tells its receivers nothing.
    fn announce_mode(&self, state: &mut WatcherState) -> bool {
        let Some(entry) = state.entry_mut(&self.folder) else {
            return false;
        };
        let parked = matches!(self.tree_watch, TreeWatch::RootGone) && self.tick.is_none();
        entry.mode = (!parked).then_some(self.mode);
        self.shared.publish_root(state, &self.folder.key);
        true
    }

    fn announce_repository_change(&self) {
        // No receiver is listening when nothing reprobes yet.
        if self
            .shared
            .repository_changes
            .send(self.folder.key.clone())
            .is_err()
        {
            tracing::debug!("a working folder's repository changed with no receiver listening");
        }
    }

    // Changes this folder's entry, while it is still this folder's.
    fn with_entry(&self, change: impl FnOnce(&mut super::FolderEntry)) {
        if let Some(entry) = self.shared.lock_state().entry_mut(&self.folder) {
            change(entry);
        }
    }
}

async fn next_notice<W: Watcher + Send + 'static>(
    watch: Option<&mut ObservedFolders<W>>,
) -> Option<FileWatchNotice> {
    match watch {
        Some(watch) => watch.next_notice().await,
        None => std::future::pending().await,
    }
}

async fn tick_due(tick: Option<&SlowTick>) {
    match tick {
        Some(tick) => tick.due.notified().await,
        None => std::future::pending().await,
    }
}

async fn ignored_read_done(read: &mut Option<IgnoredRead>) -> Result<HashSet<Vec<u8>>, GitError> {
    match read {
        Some(pending) => {
            let outcome = pending.await;
            *read = None;
            outcome
        }
        None => std::future::pending().await,
    }
}
