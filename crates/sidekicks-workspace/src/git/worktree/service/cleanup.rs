//! The sweep of retired folders. It records its decision to delete, removes the tree's record, then
//! the folder, then stamps `cleaned_at`, so a crash between steps leaves a row the next pass
//! finishes by its path, and never a cleanup recorded that did not happen.
//!
//! - A retired tree holding what the person could lose is never deleted: it is kept aside whole
//!   and listed with the removed worktrees, or, on a mount no longer attached, left where it is.
//! - A tree a run works in, or any live workspace of any mount stands at or inside, a session's or
//!   a workflow run's, or any attached mount's root lies inside, is left for a later pass. The
//!   folder is held as one being deleted from before that read until it is deleted or kept aside,
//!   and a write of a workspace or a mount into it meanwhile waits for that to end, so none
//!   arrives between the read and the delete. A folder the daemon cannot resolve holds back only
//!   the trees its path lies in, and the pass resolves each folder once for all its trees.
//! - Before a folder goes, the processes the daemon started in it are ended through their owners,
//!   and git's built-in file-watch daemon for the tree is stopped, since nothing else would end it
//!   once its folder is gone.

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountState;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::place_column;
use tokio_util::sync::CancellationToken;

use super::{
    RecordRetirementOptions, WORKTREE_ROW_COLUMNS, WorktreeService, WorktreeServiceError,
    worktree_row_of,
};
use crate::folder::canonical_path::folder_key;
use crate::git::branch_name_pattern::last_fatal_line;
use crate::git::process::{GitCall, GitError, GitRunner, in_folder};
use crate::git::worktree::copies::{self, Task};
use crate::git::worktree::creation::disk;
use crate::git::worktree::naming::is_named_worktree_folder;
use crate::git::worktree::occupancy::{FolderKeys, OccupancyReadError};
use crate::git::worktree::reads::{LinkedTreeRecordError, read_linked_tree_record};
use crate::git::worktree::removal::{
    FolderProcessHold, FolderProcessOwner, FolderProcessesEndError, end_processes_in_folder,
};
use crate::git::worktree::risks::{
    RemovalRiskReadError, has_something_to_lose, read_removal_risk_reading,
};
use crate::git::worktree::rows::{WorktreeRow, live_worktree_state_predicate};
use crate::git::worktree::tree_records::read_index_entry_count;
use crate::wsl::distribution_place;

// The stop's own bound, just past the 30 s git's stop waits for the daemon to exit, so a wedged
// daemon holds its caller no longer than that.
const FILE_WATCH_STOP_TIMEOUT: Duration = Duration::from_secs(35);
// git's exit when its stop finds no file-watch daemon to stop.
const FILE_WATCH_STOP_NOTHING_EXIT_CODE: i32 = 128;
// git's line when no file-watch daemon runs for the tree.
const FILE_WATCH_STOP_NOT_RUNNING_LINE: &str = "fatal: fsmonitor--daemon is not running";
// git's lines, around the folder it names, when it refuses the daemon to a repository it cannot
// watch for good (bare, virtual, without Unix sockets). git makes that check before every start as
// before the stop, so such a repository has no daemon the stop could reach. A failed check is left
// out, since it can pass again and a daemon started earlier still runs; a remote repository is
// let through on the stop itself.
const FILE_WATCH_INCOMPATIBLE_LINES: [(&str, &str); 3] = [
    (
        "fatal: bare repository '",
        "' is incompatible with fsmonitor",
    ),
    (
        "fatal: virtual repository '",
        "' is incompatible with fsmonitor",
    ),
    (
        "fatal: socket directory '",
        "' is incompatible with fsmonitor due to lack of Unix sockets support",
    ),
];

// A pending discard owns its live or retired row through repair. A failed repair
// must leave even an empty checkout slot for the next pass to resolve.
const NO_PENDING_DISCARD: &str = "wt.id NOT IN (
         SELECT original_worktree_id FROM removed_worktrees WHERE removed_at IS NULL)";

// Live worktrees on a mount no longer `attached`.
static SELECT_SWEEPABLE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {WORKTREE_ROW_COLUMNS}
  FROM worktrees AS wt JOIN repo_mounts AS mount ON mount.id = wt.repo_mount_id
 WHERE mount.state <> '{}' AND {} AND {NO_PENDING_DISCARD}
 ORDER BY wt.created_at ASC, wt.id ASC",
        <&'static str>::from(RepoMountState::Attached),
        live_worktree_state_predicate("wt")
    )
});

// Whether a run works in the tree, or a workspace stands in it, is decided per row by resolved
// path just before its removal, never here. A live tree at the same folder, one put back there,
// owns the folder now, so the retired row leaves it alone.
static SELECT_UNCLEANED_RETIRED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {WORKTREE_ROW_COLUMNS}, mount.place, wt.retired_risk_digest,
       wt.cleanup_started_at, mount.state = '{attached}'
  FROM worktrees AS wt JOIN repo_mounts AS mount ON mount.id = wt.repo_mount_id
 WHERE wt.state = '{retired}' AND wt.cleaned_at IS NULL
   AND {NO_PENDING_DISCARD}
   AND NOT EXISTS (
         SELECT 1 FROM worktrees AS live
          WHERE live.fs_root = wt.fs_root AND {live})
 ORDER BY wt.updated_at ASC, wt.id ASC",
        attached = <&'static str>::from(RepoMountState::Attached),
        retired = <&'static str>::from(WorktreeState::Retired),
        live = live_worktree_state_predicate("live"),
    )
});

const MARK_CLEANUP_STARTED_SQL: &str = "UPDATE worktrees
    SET cleanup_started_at = @now, updated_at = @now
  WHERE id = @worktree_id AND cleaned_at IS NULL AND cleanup_started_at IS NULL";

/// Keeps a retired tree whose folder holds what the person could lose, for them to decide on.
pub trait RetiredWorktreeKeeper: Send + Sync {
    /// Moves the retired tree aside whole as a kept copy the removed list shows, its row stamped
    /// cleaned in the write that lists the copy, keeping `process_holds`, the holds of the owners
    /// whose processes in the folder were ended and the cleanup's own hold on the folder, until
    /// the move lands, even after its caller stops waiting. Fails with the move's or the write's
    /// failure.
    fn keep_retired_aside<'a>(
        &'a self,
        row: &'a WorktreeRow,
        process_holds: Vec<FolderProcessHold>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// What one cleanup pass did, in the order it did it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeCleanupReport {
    /// Trees retired because their mount is no longer attached, their folders left on disk.
    pub retired: Vec<WorktreeId>,
    /// Trees whose folder was removed and whose `cleaned_at` was stamped.
    pub cleaned: Vec<WorktreeId>,
    /// Retired trees whose folder held something new, kept aside or left where they are.
    pub kept: Vec<WorktreeId>,
    /// Retired trees left for a later pass because a run works in them or a workspace stands in
    /// them.
    pub deferred: Vec<WorktreeId>,
    /// The entries git's index listed across the cleaned trees whose record the pass removed,
    /// read before each record went: their tracked files, never untracked or ignored ones.
    pub cleaned_index_entries: u64,
}

/// Why cleaning one retired tree failed.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeCleanupError {
    /// A row read or write, a retirement or a folder's resolve failed.
    #[error(transparent)]
    Service(#[from] WorktreeServiceError),
    /// The stored folder is not `<worktrees>/<project slug>/<name>`, the only shape a name plan
    /// makes, so a recursive removal could reach a kept copy, another project or anything else.
    #[error("its stored folder is not one a name plan makes")]
    UnnamedFolder,
    /// Who stands in the tree could not be read.
    #[error(transparent)]
    Occupancy(Box<OccupancyReadError>),
    /// git's record of the tree could not be read.
    #[error(transparent)]
    Record(#[from] LinkedTreeRecordError),
    /// What the tree holds could not be read.
    #[error(transparent)]
    RiskRead(#[from] RemovalRiskReadError),
    /// A process the daemon started in the tree could not be ended.
    #[error(transparent)]
    EndProcesses(#[from] FolderProcessesEndError),
    /// The tree's git file-watch daemon could not be stopped.
    #[error("{}", file_watch_stop_message(.0))]
    FileWatchStop(#[source] GitError),
    /// The tree's record or folder could not be removed.
    #[error("the tree's record or folder could not be removed")]
    Removal(#[source] io::Error),
    /// The kept worktrees' store could not keep the tree aside.
    #[error("the tree could not be kept aside")]
    KeepAside(#[source] Box<dyn Error + Send + Sync>),
}

impl From<OccupancyReadError> for WorktreeCleanupError {
    fn from(error: OccupancyReadError) -> Self {
        Self::Occupancy(Box::new(error))
    }
}

/// One failure of a cleanup pass: the rows it would sweep could not be read, or one row failed.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeCleanupFailure {
    /// The rows to sweep could not be read.
    #[error("the worktrees to clean up could not be read")]
    Rows(#[source] WorktreeServiceError),
    /// One tree's retirement or cleanup failed.
    #[error("worktree {worktree_id}: {cause}")]
    Tree {
        /// The tree.
        worktree_id: WorktreeId,
        /// Why.
        #[source]
        cause: WorktreeCleanupError,
    },
}

// A retired, uncleaned tree as the sweep reads it, with what its retirement recorded and its
// mount.
struct RetiredFolderRow {
    row: WorktreeRow,
    place: Option<Place>,
    retired_risk_digest: Option<String>,
    is_cleanup_started: bool,
    is_mount_attached: bool,
}

// What became of one retired folder.
enum RetiredFolderOutcome {
    // Removed, with the entries its index listed.
    Cleaned { index_entries: u64 },
    Kept,
    Deferred,
}

impl WorktreeService {
    /// One sweep: retires live trees on a mount no longer attached, stamping them cleaned so their
    /// folders stay on disk, then empties each retired folder with no `cleaned_at` while no run
    /// works in it and no live workspace of any mount stands at or inside it. A folder whose risk
    /// read shows nothing to lose, or the same as its retirement recorded, is deleted: the
    /// processes `owners` started in it ended, then git's record, then the folder, then the stamp.
    /// One holding anything more has those processes ended and goes to `keeper`, or on a mount no
    /// longer attached is left where it is, since a detach touches nothing on disk. A row that
    /// fails does not stop the others; once every row has been tried, every failure is returned
    /// together. The pass is idempotent and re-entrant, and once `cancel` is canceled it stops
    /// between rows, leaving the rest to the next pass.
    pub async fn cleanup_pass(
        &self,
        keeper: &dyn RetiredWorktreeKeeper,
        owners: &[Arc<dyn FolderProcessOwner>],
        cancel: &CancellationToken,
    ) -> Result<WorktreeCleanupReport, SettleFailures<WorktreeCleanupFailure>> {
        let mut report = WorktreeCleanupReport::default();
        let mut outcomes: Vec<Result<(), WorktreeCleanupFailure>> = Vec::new();
        match self
            .deps
            .reads
            .read(ReadLength::Short, read_sweepable)
            .await
        {
            Ok(sweepable) => {
                for row in sweepable {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let options = RecordRetirementOptions {
                        is_folder_left_on_disk: true,
                        ..RecordRetirementOptions::default()
                    };
                    match self.record_retirement(&row, options).await {
                        Ok(()) => report.retired.push(row.id),
                        Err(WorktreeServiceError::AlreadyRetired { .. }) => {}
                        Err(failure) => outcomes.push(Err(WorktreeCleanupFailure::Tree {
                            worktree_id: row.id,
                            cause: failure.into(),
                        })),
                    }
                }
            }
            Err(failure) => outcomes.push(Err(WorktreeCleanupFailure::Rows(failure))),
        }
        match self
            .deps
            .reads
            .read(ReadLength::Short, read_uncleaned_retired)
            .await
        {
            Ok(retired) => {
                // Shared by the pass's trees, so each folder is resolved once.
                let mut keys = FolderKeys::default();
                for retired in retired {
                    if cancel.is_cancelled() {
                        break;
                    }
                    match self
                        .clean_retired_folder(&retired, keeper, owners, &mut keys)
                        .await
                    {
                        Ok(RetiredFolderOutcome::Cleaned { index_entries }) => {
                            report.cleaned.push(retired.row.id);
                            report.cleaned_index_entries += index_entries;
                        }
                        Ok(RetiredFolderOutcome::Kept) => {
                            report.kept.push(retired.row.id);
                        }
                        Ok(RetiredFolderOutcome::Deferred) => {
                            report.deferred.push(retired.row.id);
                        }
                        Err(cause) => outcomes.push(Err(WorktreeCleanupFailure::Tree {
                            worktree_id: retired.row.id,
                            cause,
                        })),
                    }
                }
            }
            Err(failure) => outcomes.push(Err(WorktreeCleanupFailure::Rows(failure))),
        }
        settle_all(outcomes, "the worktree cleanup").map(|_| report)
    }

    // Empties one retired folder, keeps it aside, or leaves it for a later pass while it is in use.
    async fn clean_retired_folder(
        &self,
        retired: &RetiredFolderRow,
        keeper: &dyn RetiredWorktreeKeeper,
        owners: &[Arc<dyn FolderProcessOwner>],
        keys: &mut FolderKeys,
    ) -> Result<RetiredFolderOutcome, WorktreeCleanupError> {
        let row = &retired.row;
        let folder = Path::new(row.fs_root.as_str());
        let place = retired.place.as_ref();
        if !copies::is_available(&self.deps.git, place) {
            return Ok(RetiredFolderOutcome::Deferred);
        }
        let root = disk::root(&self.deps.git, place, &self.deps.worktrees_folder)
            .await
            .map_err(WorktreeServiceError::Folder)?;
        if !is_named_worktree_folder(&root, folder) {
            return Err(WorktreeCleanupError::UnnamedFolder);
        }
        let folder_key = folder_key(&self.deps.git, place, folder)
            .await
            .map_err(WorktreeServiceError::Folder)?;
        // Handed to the delete or the keep-aside, so it lasts as long as they do; none while a
        // workspace or a mount is being written there, which the next pass reads.
        let Some(deletion) = self.deps.occupancy.hold_for_deletion(&folder_key) else {
            return Ok(RetiredFolderOutcome::Deferred);
        };
        // Decided per row, right before removal: earlier removals are waits a run can start in.
        if self.is_folder_in_use(place, row, &folder_key, keys).await? {
            return Ok(RetiredFolderOutcome::Deferred);
        }
        // Read while git still knows the tree, which names the record only from inside it. A pass
        // after a crash that already removed the record reads none and removes the folder alone.
        let is_folder_present = copies::exists(&self.deps.git, place, folder)
            .await
            .map_err(WorktreeServiceError::Folder)?;
        let record_folder = if is_folder_present {
            read_linked_tree_record(&self.deps.git, place, folder).await?
        } else {
            None
        };
        // A removal a crash cut short while git still knows the tree is checked again, since work
        // may have been added to it since that pass decided.
        if !retired.is_cleanup_started || record_folder.is_some() {
            if is_folder_present && self.holds_something_new(retired).await? {
                if retired.is_mount_attached {
                    let mut process_holds = end_processes_in_folder(owners, &folder_key).await?;
                    process_holds.push(Box::new(deletion));
                    keeper
                        .keep_retired_aside(row, process_holds)
                        .await
                        .map_err(WorktreeCleanupError::KeepAside)?;
                } else {
                    self.stamp_cleaned(&row.id).await?;
                }
                return Ok(RetiredFolderOutcome::Kept);
            }
            if !retired.is_cleanup_started {
                self.mark_cleanup_started(&row.id).await?;
            }
        }
        let mut holds = if is_folder_present {
            end_processes_in_folder(owners, &folder_key).await?
        } else {
            Vec::new()
        };
        holds.push(Box::new(deletion));
        let index_entries = match &record_folder {
            Some(record_folder) => {
                if let Some(watch) = FileWatch::for_git(&self.deps.git, place)
                    .await
                    .map_err(WorktreeCleanupError::FileWatchStop)?
                {
                    let current = read_linked_tree_record(&self.deps.git, place, folder).await?;
                    if current.as_ref() != Some(record_folder) {
                        return Ok(RetiredFolderOutcome::Deferred);
                    }
                    watch
                        .stop(folder, record_folder)
                        .await
                        .map_err(WorktreeCleanupError::FileWatchStop)?;
                }
                count_index_entries(&self.deps.git, place, record_folder).await
            }
            None => 0,
        };
        if let Some(distribution) = distribution_place(place) {
            // The guest may be deleting files after the cleanup pass stops waiting.
            let task = Task::Clean(record_folder, folder.into());
            let git = self.deps.git.clone();
            let distribution = distribution.clone();
            tokio::spawn(async move {
                let _holds = holds;
                copies::request::<()>(&git, &distribution, task).await
            })
            .await
            .map_err(|error| WorktreeCleanupError::Removal(error.into()))?
            .map_err(WorktreeCleanupError::Removal)?;
        } else {
            remove_record_and_folder(record_folder, folder, holds)
                .await
                .map_err(WorktreeCleanupError::Removal)?;
        }
        self.stamp_cleaned(&row.id).await?;
        Ok(RetiredFolderOutcome::Cleaned { index_entries })
    }

    // A run works in the tree, by the test its removal refuses on, or any live workspace of any
    // mount or any attached mount's root lies at or inside its folder, whose key is `folder_key`.
    async fn is_folder_in_use(
        &self,
        place: Option<&Place>,
        row: &WorktreeRow,
        folder_key: &Path,
        keys: &mut FolderKeys,
    ) -> Result<bool, WorktreeCleanupError> {
        if self.running_session_in(row, place).await?.is_some() {
            return Ok(true);
        }
        Ok(self
            .deps
            .occupancy
            .is_stood_in(
                &self.deps.git,
                place,
                Path::new(row.fs_root.as_str()),
                folder_key,
                keys,
            )
            .await?)
    }

    // Git shows something in the tree to lose beyond what its retirement recorded: anything at all
    // for a removal the person confirmed, anything new for a tree the daemon could not hand over.
    async fn holds_something_new(
        &self,
        retired: &RetiredFolderRow,
    ) -> Result<bool, WorktreeCleanupError> {
        let reading = read_removal_risk_reading(
            &self.deps.git,
            retired.place.as_ref(),
            Path::new(retired.row.fs_root.as_str()),
        )
        .await?;
        Ok(has_something_to_lose(&reading.risks)
            && retired.retired_risk_digest.as_deref() != Some(reading.digest.as_str()))
    }

    async fn mark_cleanup_started(
        &self,
        worktree_id: &WorktreeId,
    ) -> Result<(), WorktreeServiceError> {
        let worktree_id = worktree_id.text();
        self.deps
            .writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(MARK_CLEANUP_STARTED_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@worktree_id", worktree_id.as_str()),
                    text_binding("@now", WireInstant::now().as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }
}

/// Includes Git's final fatal line on the disk where the stop ran, before a
/// distribution sends its error to the desktop.
pub(crate) fn file_watch_stop_message(source: &GitError) -> String {
    let message = "the worktree's git file-watch daemon could not be stopped";
    if let GitError::Exited { stderr, .. } = source
        && let Some(line) = last_fatal_line(stderr)
    {
        return format!("{message}: {line}");
    }
    message.to_owned()
}

/// A Git installation with built-in file watches. Resolve support before checking
/// ownership so the first Git version probe cannot delay a verified stop.
pub(crate) struct FileWatch<'a> {
    git: &'a GitRunner,
    place: Option<&'a Place>,
}

impl<'a> FileWatch<'a> {
    /// Returns the watch capability or fails with Git's probe error.
    pub(crate) async fn for_git(
        git: &'a GitRunner,
        place: Option<&'a Place>,
    ) -> Result<Option<Self>, GitError> {
        Ok(git
            .has_built_in_file_watch(place)
            .await?
            .then_some(Self { git, place }))
    }

    /// Stops a watch even if the repository now disables it. Allows remote volumes and
    /// accepts Git's answer that none runs. Fails with Git's error, including a timeout.
    pub(crate) async fn stop(self, folder: &Path, record: &Path) -> Result<(), GitError> {
        // A relative .git pointer can resolve to a different repository after a move.
        let mut arguments = vec![
            "--git-dir".into(),
            record.as_os_str().to_owned(),
            "--work-tree".into(),
            folder.as_os_str().to_owned(),
        ];
        arguments.extend(in_folder(
            folder,
            &[
                "-c",
                "fsmonitor.allowRemote=true",
                "fsmonitor--daemon",
                "stop",
            ],
        ));
        let stop = GitCall::read(arguments).with_timeout(Some(FILE_WATCH_STOP_TIMEOUT));
        match self.git.run(self.place, stop).await {
            Ok(_) => Ok(()),
            Err(GitError::Exited {
                code: Some(FILE_WATCH_STOP_NOTHING_EXIT_CODE),
                stderr,
                ..
            }) if is_nothing_to_stop(&stderr) => Ok(()),
            Err(failure) => Err(failure),
        }
    }
}

// Whether git's stop failed because there is no daemon to stop: none runs for the tree, or the
// repository is one git refuses a daemon to for good.
fn is_nothing_to_stop(stderr: &str) -> bool {
    last_fatal_line(stderr).is_some_and(|line| {
        line == FILE_WATCH_STOP_NOT_RUNNING_LINE
            || FILE_WATCH_INCOMPATIBLE_LINES.iter().any(|(before, after)| {
                line.strip_prefix(before)
                    .and_then(|rest| rest.strip_suffix(after))
                    .is_some_and(|folder| !folder.is_empty())
            })
    })
}

/// Removes the tree's record, where git still has one, then its folder, on a blocking thread that
/// keeps `holds` until both are gone, even once its caller stops waiting.
pub(crate) async fn remove_record_and_folder(
    record_folder: Option<PathBuf>,
    folder: &Path,
    holds: Vec<FolderProcessHold>,
) -> io::Result<()> {
    let folder = folder.to_path_buf();
    run_on_blocking_thread(move || {
        let _holds = holds;
        if let Some(record_folder) = &record_folder {
            sidekicks_platforms::remove_tree(record_folder)?;
        }
        sidekicks_platforms::remove_tree(&folder)
    })
    .await
    .map_err(io::Error::from)
}

// The entries the tree's index in `record_folder` lists, for the pass's budget; an index that
// cannot be read is logged and counts none, since the count never decides the removal.
async fn count_index_entries(git: &GitRunner, place: Option<&Place>, record_folder: &Path) -> u64 {
    match distribution_place(place) {
        Some(distribution) => {
            copies::request(git, distribution, Task::Index(record_folder.into())).await
        }
        None => read_index_entry_count(record_folder).await,
    }
    .unwrap_or_else(|failure| {
        tracing::warn!(
            error = &failure as &(dyn Error + 'static),
            "a retired tree's index could not be read; its entries are not counted"
        );
        0
    })
}

fn read_sweepable(connection: &Connection) -> Result<Vec<WorktreeRow>, WorktreeServiceError> {
    Ok(connection
        .prepare_cached(SELECT_SWEEPABLE_SQL.as_str())?
        .query_map([], worktree_row_of)?
        .collect::<rusqlite::Result<_>>()?)
}

fn read_uncleaned_retired(
    connection: &Connection,
) -> Result<Vec<RetiredFolderRow>, WorktreeServiceError> {
    Ok(connection
        .prepare_cached(SELECT_UNCLEANED_RETIRED_SQL.as_str())?
        .query_map([], |row| {
            Ok(RetiredFolderRow {
                row: worktree_row_of(row)?,
                place: place_column(row, 7)?,
                retired_risk_digest: row.get(8)?,
                is_cleanup_started: row.get::<_, Option<String>>(9)?.is_some(),
                is_mount_attached: row.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests;
