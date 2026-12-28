//! Removing a worktree the daemon made. A plain removal is refused while an agent runs in the tree
//! or while the tree holds anything to lose, ignored files included; it records the retirement and
//! leaves the folder to the cleanup's sweep. A discard keeps the tree whole: it ends the processes
//! working in it and git's file-watch daemon for it, writes the kept copy's row, moves the tree
//! aside with everything git needs to put it back, records the retirement and the finished kept
//! copy in one write, then removes the tree's own record from the repository. Either way every
//! session in the tree is moved back to the repository's own checkout. A retired tree the sweep
//! finds holding something new is kept aside the same way.
//!
//! Every path that moves or deletes a tree's folder first ends the processes the daemon started
//! in it, the owners of those processes all together. One tree's removals and keepings aside take
//! turns, each run in a task of its own that holds the tree's turn and the owners' holds until it
//! ends, so a caller that stops waiting never leaves half of one done, lets no second removal in
//! and lets no process start in the folder before its move lands; the second of two pressed
//! together finds the tree retired. A discard's move and its record run on the kept copy's lock,
//! the one the removed list's put-back and deletion take. A tree's sessions are swept once that
//! lock is let go, since the sweep takes the workspace locks, which come before it, and while the
//! folder's opens are still held. The discards a crash cut short are put right first, by the
//! repair.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::{BoxFuture, join_all};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_contracts::worktree::lifecycle::{
    KeptWorktree, RemovedWorktreeId, RetiredWorktreeState, WorktreeId,
    WorktreeRetireConflictDetails, WorktreeRetireIncompleteDetails, WorktreeRetireRequest,
    WorktreeRetireResponse, WorktreeState,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::{HeldWorkEnd, KeyHold, KeyedLock};
use sidekicks_std::settle_all::SettleFailures;

use crate::folder::canonical_path::folder_key;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::copies::{self, Row, Task, exchange};
use crate::git::worktree::errors::WorktreeRefusal;
use crate::git::worktree::kept_copy::folder_move::FolderMoveError;
use crate::git::worktree::kept_copy::held_work::{HeldWorkSubject, log_landed_late};
use crate::git::worktree::kept_copy::original::WorktreeSource;
use crate::git::worktree::kept_copy::{
    KeepFailure, KeepStepError, KeptCopyTools, MoveAsideError, MovedAsideWorktree, UndoPlacement,
    WorktreeAside, move_worktree_aside,
};
use crate::git::worktree::occupancy::MountOccupancyReader;
use crate::git::worktree::reads::tree_name_of;
use crate::git::worktree::removed_store::rollback::ReturningTree;
use crate::git::worktree::removed_store::rows::{KeptWorktreeRecord, finish_retirement_statement};
use crate::git::worktree::removed_store::{
    RemovedWorktreeStore, RemovedWorktreeStoreError, kept_folder_for,
};
use crate::git::worktree::risks::{has_something_to_lose, read_removal_risks};
use crate::git::worktree::rows::{AttachedMountRow, WorktreeRow};
use crate::git::worktree::service::cleanup::{RetiredWorktreeKeeper, file_watch_stop_message};
use crate::git::worktree::service::{
    RecordRetirementOptions, WorktreeService, WorktreeServiceError,
};
use crate::git::worktree::tree_records::ownership::RegisteredWorktree;
use crate::wsl::distribution_place;

mod repair;
#[cfg(test)]
pub(crate) mod test_owner;

pub use self::repair::{InterruptedKeptCopyFailure, InterruptedKeptCopyRepair};

/// What an owner keeps holding once its processes in a folder have ended, so none starts there
/// again until it drops; its caller drops it once the folder's move or deletion has landed.
pub type FolderProcessHold = Box<dyn Send + Sync>;

/// Only explicit removal may stop occupants. Automatic cleanup leaves them running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FolderAction {
    /// Keep the folder if any process is using it.
    RequireIdle,
    /// End processes before the folder is moved or removed.
    Close,
}

/// An owner of processes the daemon started, which ends those working in a folder about to be
/// moved or deleted: the setup card's commands, the Terminal pane's shells.
pub trait FolderProcessOwner: Send + Sync {
    /// Holds new starts outside the folder. With `RequireIdle`, fail if any process is inside.
    /// With `Close`, wait for every matching process to exit.
    fn hold_processes_in_folder<'a>(
        &'a self,
        folder: &'a Path,
        action: FolderAction,
    ) -> BoxFuture<'a, Result<FolderProcessHold, Box<dyn Error + Send + Sync>>>;
}

/// Why the processes in a folder were not all ended: each owner's failure, in the owners' order.
#[derive(Debug)]
pub struct FolderProcessesEndError {
    /// Each failing owner's failure, kept whole.
    pub failures: Vec<Box<dyn Error + Send + Sync>>,
}

impl fmt::Display for FolderProcessesEndError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the processes started in the folder could not all be ended")?;
        for failure in &self.failures {
            write!(formatter, "; {}", describe_error(failure.as_ref()))?;
        }
        Ok(())
    }
}

impl Error for FolderProcessesEndError {}

/// Obtain every owner's hold in parallel, observing the same policy for each.
/// Answers every owner's hold, which the caller keeps until the folder's move or deletion lands.
/// Fails with every owner's failure.
pub(crate) async fn hold_processes_in_folder(
    owners: &[Arc<dyn FolderProcessOwner>],
    folder: &Path,
    action: FolderAction,
) -> Result<Vec<FolderProcessHold>, FolderProcessesEndError> {
    let mut holds = Vec::new();
    let mut failures = Vec::new();
    for ended in join_all(
        owners
            .iter()
            .map(|owner| owner.hold_processes_in_folder(folder, action)),
    )
    .await
    {
        match ended {
            Ok(hold) => holds.push(hold),
            Err(failure) => failures.push(failure),
        }
    }
    if failures.is_empty() {
        Ok(holds)
    } else {
        Err(FolderProcessesEndError { failures })
    }
}

/// The removed tree whose sessions a sweep moves out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeSweep {
    /// The mount the tree was on.
    pub repo_mount_id: RepoMountId,
    /// The tree.
    pub worktree_id: WorktreeId,
    /// The tree's folder, as its row stores it.
    pub folder: FilesystemPath,
}

/// Moves every session out of a removed tree.
pub trait WorktreeSessionSweep: Send + Sync {
    /// Moves every session standing in the swept folder to the repository's own checkout, clears
    /// every pending move to it, and records one `session.sweptToCheckout` per session moved.
    /// It runs while the folder's opens are held, so it never waits on an open in the folder.
    /// Fails with the move's failure. A later sweep of the same tree finishes it.
    fn sweep_to_repo_root<'a>(
        &'a self,
        sweep: &'a WorktreeSweep,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// What the removal runs with; the kept copy's lock, the names in use and the copies under way
/// are the store's, so the removal and the store never hold two.
pub struct WorktreeRemovalDeps {
    /// The daemon's git entry point.
    pub git: GitRunner,
    /// The worktree service, which reads and retires the tree's row.
    pub worktrees: Arc<WorktreeService>,
    /// The kept worktrees' store, which writes and lists the kept copy's row.
    pub removed_worktrees: Arc<RemovedWorktreeStore>,
    /// The daemon's one occupancy reader, for the sessions standing in a tree.
    pub occupancy: MountOccupancyReader,
    /// Every owner of processes the daemon starts in a tree, each ended before the tree moves.
    pub process_owners: Vec<Arc<dyn FolderProcessOwner>>,
    /// Moves a removed tree's sessions back to the repository's checkout.
    pub sessions: Arc<dyn WorktreeSessionSweep>,
    /// The daemon's worktrees folder, where the repair looks for copies a crash left.
    pub worktrees_folder: PathBuf,
}

/// Why a removal, a keeping aside or a repair failed.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeRemovalError {
    /// The removal was refused: an unknown tree, an agent running in it, something to lose, a
    /// folder a program holds, or a copy across volumes whose original stayed.
    #[error(transparent)]
    Refused(#[from] WorktreeRefusal),
    /// A process the daemon started in the tree could not be ended; nothing moved.
    #[error(transparent)]
    EndProcesses(#[from] FolderProcessesEndError),
    /// git's file-watch daemon for the tree could not be stopped; nothing moved.
    #[error("{}", file_watch_stop_message(.0))]
    FileWatchStop(#[source] GitError),
    /// Whether a folder exists could not be read, or a leftover copy could not be removed.
    #[error("a worktree's folder could not be read or removed")]
    Folder(#[source] io::Error),
    /// The tree's sessions could not be moved to the repository's checkout.
    #[error("the worktree's sessions could not be moved to the repository's checkout")]
    Sweep(#[source] Box<dyn Error + Send + Sync>),
    /// git's record of the moved tree could not be removed, once its retirement was recorded.
    #[error("{}", record_removal_message(.sweep.as_deref()))]
    RecordRemoval {
        /// The removal's failure.
        #[source]
        record: RemovedWorktreeStoreError,
        /// The sweep's failure, when the sweep after it failed too.
        sweep: Option<Box<dyn Error + Send + Sync>>,
    },
    /// A read, a write, a git call or a file step failed.
    #[error(transparent)]
    Failed(Box<dyn Error + Send + Sync>),
    /// The task that ran the removal or the keeping aside under its lock ended without answering.
    #[error("the removal ended without an answer")]
    Unanswered(#[from] HeldWorkEnd),
}

impl From<WorktreeRemovalError> for HandlerError {
    /// A refusal is answered with its code; every other failure is a fault.
    fn from(error: WorktreeRemovalError) -> Self {
        match error {
            WorktreeRemovalError::Refused(refusal) => Self::Refused(refusal.into()),
            fault @ (WorktreeRemovalError::EndProcesses(_)
            | WorktreeRemovalError::FileWatchStop(_)
            | WorktreeRemovalError::Folder(_)
            | WorktreeRemovalError::Sweep(_)
            | WorktreeRemovalError::RecordRemoval { .. }
            | WorktreeRemovalError::Failed(_)
            | WorktreeRemovalError::Unanswered(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

impl From<WorktreeServiceError> for WorktreeRemovalError {
    fn from(failure: WorktreeServiceError) -> Self {
        match failure {
            WorktreeServiceError::Refused(refusal) => Self::Refused(refusal),
            failure @ (WorktreeServiceError::MountRefused(_)
            | WorktreeServiceError::AlreadyRetired { .. }
            | WorktreeServiceError::RowVanished { .. }
            | WorktreeServiceError::RowMoved(_)
            | WorktreeServiceError::Pool(_)
            | WorktreeServiceError::Database(_)
            | WorktreeServiceError::Write(_)
            | WorktreeServiceError::Emit(_)
            | WorktreeServiceError::Folder(_)
            | WorktreeServiceError::RiskRead(_)
            | WorktreeServiceError::RiskReadAndRetirement { .. }) => {
                Self::Failed(Box::new(failure))
            }
        }
    }
}

impl From<RemovedWorktreeStoreError> for WorktreeRemovalError {
    fn from(failure: RemovedWorktreeStoreError) -> Self {
        match failure {
            RemovedWorktreeStoreError::Refused(refusal) => Self::Refused(refusal),
            RemovedWorktreeStoreError::Failed(failure) => Self::Failed(failure),
            RemovedWorktreeStoreError::Unanswered(end) => Self::Unanswered(end),
        }
    }
}

fn record_removal_message(sweep: Option<&(dyn Error + Send + Sync + 'static)>) -> String {
    let message = "git's record of the moved worktree could not be removed";
    match sweep {
        Some(sweep) => format!(
            "{message}; moving its sessions to the repository's checkout failed too: {}",
            describe_error(sweep)
        ),
        None => message.to_owned(),
    }
}

/// Answers `worktree.retire`, keeps aside a retired tree the sweep must not delete, and puts right
/// the discards a crash cut short.
pub struct WorktreeRemoval {
    shared: Arc<RemovalShared>,
}

// What the removal and the work it runs in its own task share.
struct RemovalShared {
    deps: WorktreeRemovalDeps,
    // Held per tree by the task of a removal or a keeping aside, from its first read to its end.
    retirements: Arc<KeyedLock<WorktreeId>>,
}

impl WorktreeRemoval {
    /// A removal over `deps`.
    pub fn new(deps: WorktreeRemovalDeps) -> Self {
        Self {
            shared: Arc::new(RemovalShared {
                deps,
                retirements: Arc::new(KeyedLock::new()),
            }),
        }
    }

    /// Let an explicit removal or recovery already in progress finish without interference.
    pub(crate) fn try_hold_retirement(&self, tree: WorktreeId) -> Option<KeyHold<'_, WorktreeId>> {
        self.shared.retirements.try_acquire(tree).ok()
    }

    /// Removes the tree. A discard of this tree a crash cut short is put right first, and its
    /// failure answered. Refuses `worktree.retireConflict` while an agent runs in the tree, or, for
    /// a plain removal, while it holds anything to lose; a discard refuses
    /// `worktree.retireFolderHeld` when the system refuses the move, and every refusal removes
    /// nothing. A discard whose copy across volumes could not remove the original refuses
    /// `worktree.retireIncomplete`, its copy listed and the tree left live. A tree already retired
    /// has its sessions swept again, so the second of two removals of one tree, which take turns,
    /// answers it retired. Runs whole in a task of its own once the tree's turn comes, even after
    /// its caller stops waiting.
    pub async fn retire(
        &self,
        request: &WorktreeRetireRequest,
    ) -> Result<WorktreeRetireResponse, WorktreeRemovalError> {
        let shared = Arc::clone(&self.shared);
        let held_request = request.clone();
        self.shared
            .retirements
            .run_held(
                request.worktree_id,
                async move { Box::pin(shared.retire(&held_request)).await },
                log_landed_late(
                    "removing the worktree",
                    HeldWorkSubject::Worktree(request.worktree_id),
                ),
            )
            .await?
    }
}

impl RetiredWorktreeKeeper for WorktreeRemoval {
    // Runs whole in a task of its own once the tree's turn comes, which holds `process_holds`
    // until it ends, even after its caller stops waiting.
    fn keep_retired_aside<'a>(
        &'a self,
        row: &'a WorktreeRow,
        process_holds: Vec<FolderProcessHold>,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>> {
        let shared = Arc::clone(&self.shared);
        let held_row = row.clone();
        Box::pin(async move {
            let kept = self
                .shared
                .retirements
                .run_held(
                    row.id,
                    async move {
                        let _process_holds = process_holds;
                        Box::pin(shared.keep_retired_aside(&held_row)).await
                    },
                    log_landed_late(
                        "keeping the retired worktree aside",
                        HeldWorkSubject::Worktree(row.id),
                    ),
                )
                .await
                .map_err(WorktreeRemovalError::from)?;
            Ok(kept?)
        })
    }
}

impl RemovalShared {
    // The removal `WorktreeRemoval::retire` describes, run in the tree's turn.
    async fn retire(
        self: &Arc<Self>,
        request: &WorktreeRetireRequest,
    ) -> Result<WorktreeRetireResponse, WorktreeRemovalError> {
        let worktrees = &self.deps.worktrees;
        let row = worktrees.require_worktree(&request.worktree_id).await?;
        // The creator still holds the name, even before Git makes the folder.
        if row.state == WorktreeState::Creating {
            return Err(WorktreeRefusal::RetireConflict {
                details: WorktreeRetireConflictDetails::RootBusy {
                    worktree_id: row.id,
                    running_session_id: row.created_by_session_id,
                },
            }
            .into());
        }
        let place = &row.place;
        self.finish_interrupted_discards_in(place.as_ref(), &row)
            .await?;
        // Read again: the repair may have retired it.
        let row = worktrees.require_worktree(&request.worktree_id).await?;
        let place = &row.place;
        if row.state == WorktreeState::Retired {
            self.sweep(&row)
                .await
                .map_err(WorktreeRemovalError::Sweep)?;
            return Ok(retired(row.id, None));
        }
        let folder = PathBuf::from(row.fs_root.as_str());
        let (running, has_folder) = tokio::join!(
            worktrees.read_running_session(&row.id),
            copies::exists(&self.deps.git, place.as_ref(), &folder)
        );
        if let Some(running_session_id) = running? {
            return Err(WorktreeRefusal::RetireConflict {
                details: WorktreeRetireConflictDetails::RootBusy {
                    worktree_id: row.id,
                    running_session_id,
                },
            }
            .into());
        }
        let has_folder = has_folder.map_err(WorktreeRemovalError::Folder)?;
        if !request.discard && has_folder {
            let occupying = self.read_occupying(place.as_ref(), &row, &folder).await?;
            let risks = read_removal_risks(&self.deps.git, place.as_ref(), &folder, occupying)
                .await
                .map_err(|failure| WorktreeRemovalError::Failed(Box::new(failure)))?;
            if has_something_to_lose(&risks) {
                return Err(WorktreeRefusal::RetireConflict {
                    details: WorktreeRetireConflictDetails::HasChanges {
                        worktree_id: row.id,
                        risks,
                    },
                }
                .into());
            }
        }
        // Identify after resolving the key. Both a plain retirement and a discard
        // may stop our processes, but only in the registered tree.
        let (source, _process_holds) = if has_folder {
            let key = folder_key(&self.deps.git, place.as_ref(), &folder)
                .await
                .map_err(WorktreeRemovalError::Folder)?;
            let source = self
                .deps
                .removed_worktrees
                .capture_source(&row, place.as_ref())
                .await?;
            let holds =
                hold_processes_in_folder(&self.deps.process_owners, &key, FolderAction::Close)
                    .await?;
            (request.discard.then_some(source), holds)
        } else {
            (None, Vec::new())
        };
        let Some(source) = source else {
            self.record_plain_retirement(&row).await?;
            self.sweep(&row)
                .await
                .map_err(WorktreeRemovalError::Sweep)?;
            return Ok(retired(row.id, None));
        };

        let mount = worktrees.require_attached_mount(&row.repo_mount_id).await?;
        if &mount.place != place {
            return Err(WorktreeRemovalError::Folder(io::Error::other(
                "the worktree moved",
            )));
        }
        let removed_worktree_id = new_removed_worktree_id();
        let record_removal = {
            let _kept_copy = self
                .deps
                .removed_worktrees
                .kept_copy_lock()
                .acquire(removed_worktree_id)
                .await;
            self.discard_held(&row, &mount, removed_worktree_id, &source)
                .await?
        };
        self.sweep_after_record(&row, record_removal).await?;
        Ok(retired(
            row.id,
            Some(KeptWorktree {
                removed_worktree_id,
            }),
        ))
    }

    // Keeps a retired tree aside whole, as a discard would, listing it with its row stamped cleaned
    // in one write; the cleanup ended its processes first. A keeping aside of this tree a crash cut
    // short is put right first and its failure answered, so the tree is never kept aside twice. A
    // move that copied the tree whole but left the original lists the copy and stamps the row, so
    // no later sweep copies it again, and answers `worktree.retireIncomplete`.
    async fn keep_retired_aside(
        self: &Arc<Self>,
        row: &WorktreeRow,
    ) -> Result<(), WorktreeRemovalError> {
        let worktrees = &self.deps.worktrees;
        let mount = worktrees.require_attached_mount(&row.repo_mount_id).await?;
        if self
            .finish_interrupted_discards_in(mount.place.as_ref(), row)
            .await?
        {
            return Ok(());
        }
        let source = self
            .deps
            .removed_worktrees
            .capture_source(row, mount.place.as_ref())
            .await?;
        let removed_worktree_id = new_removed_worktree_id();
        let _kept_copy = self
            .deps
            .removed_worktrees
            .kept_copy_lock()
            .acquire(removed_worktree_id)
            .await;
        self.keep_aside_held(row, &mount, removed_worktree_id, &source)
            .await
    }

    // A discard's work under the kept copy's lock: the move, the retirement with the finished
    // copy, the size read and git's record removed; answers the record removal's failure, which
    // is reported once the sessions are swept.
    async fn discard_held(
        &self,
        row: &WorktreeRow,
        mount: &AttachedMountRow,
        removed_worktree_id: RemovedWorktreeId,
        source: &WorktreeSource,
    ) -> Result<Option<RemovedWorktreeStoreError>, WorktreeRemovalError> {
        let kept_folder = kept_folder_for(row, mount.place.as_ref(), &removed_worktree_id);
        let moved = self
            .move_aside(row, mount, removed_worktree_id, &kept_folder, source)
            .await?;
        let recorded = self.deps.worktrees.record_retirement(
            row,
            RecordRetirementOptions {
                removed_worktree_id: Some(removed_worktree_id),
                transactional_prelude: vec![finish_retirement_statement(
                    &removed_worktree_id,
                    &source.registered,
                    mount.place.as_ref(),
                )],
                ..RecordRetirementOptions::default()
            },
        );
        self.record_or_undo(&moved, row, recorded).await?;
        self.deps
            .removed_worktrees
            .measure_later(removed_worktree_id, kept_folder.clone());
        Ok(self
            .deps
            .removed_worktrees
            .remove_record_after_move(removed_worktree_id)
            .await
            .err())
    }

    // A keeping aside's work under the kept copy's lock, as a discard's but listing the copy with
    // the row stamped cleaned, and answering the record removal's failure at once.
    async fn keep_aside_held(
        &self,
        row: &WorktreeRow,
        mount: &AttachedMountRow,
        removed_worktree_id: RemovedWorktreeId,
        source: &WorktreeSource,
    ) -> Result<(), WorktreeRemovalError> {
        let worktrees = &self.deps.worktrees;
        let kept_folder = kept_folder_for(row, mount.place.as_ref(), &removed_worktree_id);
        let moved = self
            .move_aside(row, mount, removed_worktree_id, &kept_folder, source)
            .await?;
        let finish = finish_retirement_statement(
            &removed_worktree_id,
            &source.registered,
            mount.place.as_ref(),
        );
        let recorded = worktrees.record_kept_aside(&row.id, finish);
        self.record_or_undo(&moved, row, recorded).await?;
        self.deps
            .removed_worktrees
            .measure_later(removed_worktree_id, kept_folder.clone());
        self.deps
            .removed_worktrees
            .remove_record_after_move(removed_worktree_id)
            .await
            .map_err(|record| WorktreeRemovalError::RecordRemoval {
                record,
                sweep: None,
            })
    }

    // Moves the tree aside, its kept copy's row written first. A move that copied the tree whole
    // but left the original lists the kept copy and refuses `worktree.retireIncomplete`; a move a
    // program's open file refused, with nothing left to clean up, refuses
    // `worktree.retireFolderHeld`; any other failure is answered as the move left it.
    async fn move_aside(
        &self,
        row: &WorktreeRow,
        mount: &AttachedMountRow,
        removed_worktree_id: RemovedWorktreeId,
        kept_folder: &Path,
        source: &WorktreeSource,
    ) -> Result<MovedAsideWorktree, WorktreeRemovalError> {
        let store = &self.deps.removed_worktrees;
        let tree_folder = PathBuf::from(row.fs_root.as_str());
        let name = tree_name_of(&tree_folder)
            .map_err(|failure| WorktreeRemovalError::Failed(Box::new(failure)))?;
        let copy = WorktreeCopy::Removing {
            worktree_id: row.id,
            project_id: mount.project_id,
            name,
            copied_bytes: SafeInt::ZERO,
            total_bytes: SafeInt::ZERO,
        };
        let row_writes = store.pending_kept_copy(KeptWorktreeRecord {
            removed_worktree_id,
            worktree: row.clone(),
            registered: source.registered.clone(),
            place: mount.place.clone(),
            kept_folder: kept_folder.to_path_buf(),
        });
        let aside = WorktreeAside {
            source,
            tree_folder: &tree_folder,
            kept_folder,
            removed_worktree_id: &removed_worktree_id,
            copy: &copy,
        };
        let moved = if let Some(distribution) = distribution_place(mount.place.as_ref()) {
            copies::keep(store, distribution, aside, &row_writes).await
        } else {
            Box::pin(move_worktree_aside(
                self.kept_copy_tools(mount.place.as_ref()),
                aside,
                &row_writes,
            ))
            .await
        };
        match moved {
            Ok(moved) => Ok(moved),
            Err(MoveAsideError::Distribution(error)) => {
                Err(WorktreeRemovalError::Failed(Box::new(error)))
            }
            Err(MoveAsideError::Incomplete(failure)) => Err(self
                .list_incomplete(
                    row,
                    removed_worktree_id,
                    &source.registered,
                    kept_folder,
                    Box::new(failure),
                )
                .await?
                .into()),
            Err(MoveAsideError::Failed(failure)) if failure.cleanup_failures().is_empty() => {
                match (*failure).into_parts() {
                    (
                        KeepFailure::Steps(SettleFailures::One(KeepStepError::FileWatch(error))),
                        _,
                        _,
                    ) => Err(WorktreeRemovalError::FileWatchStop(error)),
                    (KeepFailure::Move(FolderMoveError::Held(source)), _, _) => {
                        Err(WorktreeRefusal::RetireFolderHeld {
                            worktree_id: row.id,
                            source,
                        }
                        .into())
                    }
                    (original, cleanup_failures, operation) => Err(WorktreeRemovalError::Failed(
                        Box::new(CleanupFailures::new(original, cleanup_failures, operation)),
                    )),
                }
            }
            Err(MoveAsideError::Failed(failure)) => Err(WorktreeRemovalError::Failed(failure)),
        }
    }

    // A copied return keeps both complete trees. An interrupted removal
    // retains any remaining original alongside the complete kept copy.
    async fn list_incomplete(
        &self,
        row: &WorktreeRow,
        id: RemovedWorktreeId,
        prior: &RegisteredWorktree,
        folder: &Path,
        source: Box<dyn Error + Send + Sync>,
    ) -> Result<WorktreeRefusal, WorktreeRemovalError> {
        let store = &self.deps.removed_worktrees;
        if row.state == WorktreeState::Retired {
            self.list_incomplete_retired(&row.id, id, prior).await?;
        } else {
            store.finish(&id).await?;
        }
        store.measure_later(id, folder.to_path_buf());
        Ok(WorktreeRefusal::RetireIncomplete {
            details: WorktreeRetireIncompleteDetails {
                worktree_id: row.id,
                removed_worktree_id: id,
            },
            source,
        })
    }

    // A verified return can renew the checkout under the pending row. Read
    // the latest proof and require that same repository and Git record.
    async fn list_incomplete_retired(
        &self,
        id: &WorktreeId,
        removed: RemovedWorktreeId,
        prior: &RegisteredWorktree,
    ) -> Result<(), WorktreeRemovalError> {
        let worktrees = &self.deps.worktrees;
        let row = worktrees.require_worktree(id).await?;
        let registration = row
            .registration
            .filter(|owner| prior.registration.same_record(owner))
            .ok_or_else(|| WorktreeRemovalError::Folder(io::Error::other("the worktree moved")))?;
        let verified = RegisteredWorktree {
            common: prior.common.clone(),
            registration,
        };
        let finish = finish_retirement_statement(&removed, &verified, row.place.as_ref());
        worktrees.record_kept_aside(id, finish).await?;
        Ok(())
    }

    // A failed retirement returns the checkout. A second complete copy is
    // listed as incomplete. A failed return leaves the pending row for repair.
    async fn record_or_undo(
        &self,
        moved: &MovedAsideWorktree,
        row: &WorktreeRow,
        record: impl Future<Output = Result<(), WorktreeServiceError>>,
    ) -> Result<(), WorktreeRemovalError> {
        let Err(record_failure) = record.await else {
            return Ok(());
        };
        let place = row.place.as_ref();
        let removed_worktree_id = moved.removed_worktree_id;
        let returns = ReturningTree {
            store: &self.deps.removed_worktrees,
            id: removed_worktree_id,
            prior: Some(&moved.registered),
            place,
            state: row.state,
        };
        let undone: Result<UndoPlacement, Box<dyn Error + Send + Sync>> = async {
            let placement = if let Some(distribution) = distribution_place(place) {
                exchange::<UndoPlacement>(
                    &self.deps.removed_worktrees,
                    distribution,
                    Task::UndoKeep(Box::new(moved.clone())),
                    Row::Returning(returns),
                )
                .await?
            } else {
                Box::pin(moved.undo(self.kept_copy_tools(place), &returns)).await?
            };
            if matches!(placement, UndoPlacement::Returned) {
                self.deps
                    .removed_worktrees
                    .forget_pending(&removed_worktree_id)
                    .await?;
            }
            Ok(placement)
        }
        .await;
        match undone {
            Ok(UndoPlacement::Returned) => Err(record_failure.into()),
            Ok(UndoPlacement::Copied) => Err(self
                .list_incomplete(
                    row,
                    removed_worktree_id,
                    &moved.registered,
                    &moved.kept_folder,
                    Box::new(record_failure),
                )
                .await?
                .into()),
            Err(undo_failure) => Err(WorktreeRemovalError::Failed(Box::new(
                CleanupFailures::new(record_failure, vec![undo_failure], "keeping the worktree"),
            ))),
        }
    }

    // Records a plain retirement; one another call recorded first is this call's too.
    async fn record_plain_retirement(&self, row: &WorktreeRow) -> Result<(), WorktreeRemovalError> {
        match self
            .deps
            .worktrees
            .record_retirement(row, RecordRetirementOptions::default())
            .await
        {
            Ok(()) | Err(WorktreeServiceError::AlreadyRetired { .. }) => Ok(()),
            Err(failure) => Err(failure.into()),
        }
    }

    // The sessions standing in the tree's folder.
    async fn read_occupying(
        &self,
        place: Option<&Place>,
        row: &WorktreeRow,
        folder: &Path,
    ) -> Result<Vec<SessionId>, WorktreeRemovalError> {
        let occupancy = self
            .deps
            .occupancy
            .read(&self.deps.git, place, &row.repo_mount_id)
            .await
            .map_err(|failure| WorktreeRemovalError::Failed(Box::new(failure)))?;
        let folder = folder_key(&self.deps.git, place, folder)
            .await
            .map_err(WorktreeRemovalError::Folder)?;
        Ok(occupancy
            .standing_by_folder
            .get(&folder)
            .map_or_default(|standing| standing.iter().map(|session| session.session_id).collect()))
    }

    // Sweeps the tree's sessions, then answers a failure removing its record, with a failed
    // sweep's; a later retire of the retired tree sweeps again, but nothing comes back for a
    // record left behind.
    async fn sweep_after_record(
        &self,
        row: &WorktreeRow,
        record_removal: Option<RemovedWorktreeStoreError>,
    ) -> Result<(), WorktreeRemovalError> {
        let swept = self.sweep(row).await;
        match (record_removal, swept) {
            (None, swept) => swept.map_err(WorktreeRemovalError::Sweep),
            (Some(record), swept) => Err(WorktreeRemovalError::RecordRemoval {
                record,
                sweep: swept.err(),
            }),
        }
    }

    async fn sweep(&self, row: &WorktreeRow) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.deps
            .sessions
            .sweep_to_repo_root(&WorktreeSweep {
                repo_mount_id: row.repo_mount_id,
                worktree_id: row.id,
                folder: row.fs_root.clone(),
            })
            .await
    }

    // The tools a move aside and its undo run through, at `place`.
    fn kept_copy_tools<'a>(&'a self, place: Option<&'a Place>) -> KeptCopyTools<'a> {
        KeptCopyTools {
            git: &self.deps.git,
            place,
            folder_moves: self.deps.removed_worktrees.folder_move_tools(),
        }
    }
}

fn retired(worktree_id: WorktreeId, kept: Option<KeptWorktree>) -> WorktreeRetireResponse {
    WorktreeRetireResponse {
        worktree_id,
        state: RetiredWorktreeState::Value,
        kept,
    }
}

/// A new kept copy's id, minted.
pub(crate) fn new_removed_worktree_id() -> RemovedWorktreeId {
    RemovedWorktreeId::try_from(mint_uuid_v7()).expect("a minted UUID is a removed worktree id")
}

#[cfg(test)]
pub(crate) mod tests;
