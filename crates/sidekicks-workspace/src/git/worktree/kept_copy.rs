//! The kept copy of a discarded worktree, on disk and in the repository: moving the tree aside
//! whole with git's record of it, the objects its index needs and the commits its state names, then
//! deleting and measuring what it keeps. The kept folder holds the tree under `worktree/`, git's
//! per-worktree record under `record/`, the index's objects HEAD's tree lacks as one pack under
//! `objects/`, the LFS objects its staged pointers name under `lfs-objects/` and, for a repository
//! that keeps its refs apart, the tree's refs under `ref-store/`. The commits are pinned as refs
//! under `refs/sidekicks/removed/<removed id>/`, which `git gc` keeps. The record keeps its lock:
//! nothing here unlocks a record or prunes the repository's records.
//!
//! A move aside reads Git's record of the tree, HEAD, `ORIG_HEAD` and the store settings.
//! It writes the pending row and rechecks the checkout before stopping its file watch.
//! It copies the record and the payload refs, then compares the copied index with the commit
//! it pins. The resulting objects go into the pack and the LFS store. Each stage settles before
//! cleanup, and a failed cleanup leaves the row for repair. Once the row records the copy, the
//! live index must still match under Git's lock. The folder then moves by one
//! rename, or across volumes by a copy that keeps both when the original cannot be removed
//! completely. The caller removes git's record, and the payload refs with it, once the move is
//! recorded.

use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;
use sidekicks_platforms::{HeldFolder, entry_identity, rename_without_replacing};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::tree_copy::{TreeCopyError, TreeCopyPolicy, copy_tree};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use tokio::task::JoinError;

use crate::git::process::{GitError, GitRunner};
use crate::git::turn_snapshot::capture_steps::{INDEX_LOCK_SUFFIX, IndexLock, joined};
use crate::git::worktree::copy_progress::WorktreeCopyReport;
use crate::git::worktree::kept_copy::folder_move::{
    FileSizeWalkError, FolderMoveError, FolderMoveTools, HardLinkCount, HeldLeftover, did_rename,
    prepare_copy, sum_file_sizes,
};
use crate::git::worktree::kept_copy::identity::CopyIdentity;
use crate::git::worktree::kept_copy::original::{
    Original, WorktreeSource, pending_original, require_owner, require_record,
};
use crate::git::worktree::kept_copy::pins::{delete_pins, write_pins};
use crate::git::worktree::kept_copy::saved_state::{
    HeadRefs, RepositoryStoreSettings, SavedStateError, keep_lfs_objects, keep_ref_store,
    list_index_objects_missing_from_head, pack_objects, read_head_refs, read_kept_branch,
    read_kept_head_commit, read_state_pins, read_tree_head_commit,
};
use crate::git::worktree::reads::{
    LinkedTreeRecordError, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME,
    common_folder_of_record,
};
use crate::git::worktree::removed_store::rollback::ReturnRegistration;
use crate::git::worktree::service::cleanup::{FileWatch, file_watch_stop_message};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::ownership::RegisteredWorktree;

pub mod folder_move;
pub(crate) mod held_work;
pub(super) mod identity;
pub(crate) use identity::KeptDeletion;
pub(crate) mod original;
pub(crate) mod pins;
mod rollback;
pub(crate) use rollback::UndoPlacement;
pub(crate) mod saved_state;

/// The entry of a kept folder that holds the tree itself.
pub(crate) const KEPT_TREE_ENTRY: &str = "worktree";
// Where a deletion moves the kept tree first, a name nothing else reads; a rename within one
// folder is atomic, so the tree is either whole under its own name or no longer under it.
const KEPT_TREE_DELETING_ENTRY: &str = "worktree.deleting";
/// The entry of a kept folder that holds git's per-worktree record of the tree.
pub(crate) const KEPT_RECORD_ENTRY: &str = "record";
/// The entry of a kept folder that holds the pack of the index's objects HEAD's tree lacks.
pub(crate) const KEPT_OBJECTS_ENTRY: &str = "objects";
/// The entry of a kept folder that holds the LFS objects the tree's staged pointers name.
pub(crate) const KEPT_LFS_ENTRY: &str = "lfs-objects";
/// The entry of a kept folder that holds the tree's refs, for a repository that keeps its refs
/// apart from its git folder.
pub(crate) const KEPT_REF_STORE_ENTRY: &str = "ref-store";

/// Git's temporary cookie folder, which can remain empty after file watching stops.
pub(super) const FILE_WATCH_FOLDER: &str = "fsmonitor--daemon";

// What a record holds that a kept copy leaves out: the files naming where its tree lives, which a
// put-back writes afresh, and git's file-watch socket and cookie folder, which a copy cannot take
// and a running watch churns. A `locked` file is kept, so a locked tree comes back locked.
const RECORD_ENTRIES_LEFT_OUT: [&str; 4] = [
    RECORD_GITDIR_FILE_NAME,
    RECORD_COMMONDIR_FILE_NAME,
    "fsmonitor--daemon.ipc",
    FILE_WATCH_FOLDER,
];

/// The link or file-watch entry Git itself addresses by this name. Blocks and fails
/// on a lookup error. A case variant is omitted only if it resolves to that same entry.
pub(super) fn omitted_record_name(folder: &Path, name: &OsStr) -> io::Result<Option<&'static str>> {
    for excluded in RECORD_ENTRIES_LEFT_OUT {
        if name == excluded {
            return Ok(Some(excluded));
        }
        if name.eq_ignore_ascii_case(OsStr::new(excluded))
            && let Some(named) = entry_identity(&folder.join(excluded)).none_if_missing()?
            && named.identity == entry_identity(&folder.join(name))?.identity
        {
            return Ok(Some(excluded));
        }
    }
    Ok(None)
}

/// Whether a direct record child belongs to Git's live watcher.
/// Blocks and fails on an uncertain case-insensitive match.
pub(super) fn is_watch_entry(parent: &Path, name: &OsStr) -> io::Result<bool> {
    Ok(matches!(omitted_record_name(parent, name)?,
        Some(name) if !matches!(name, RECORD_GITDIR_FILE_NAME | RECORD_COMMONDIR_FILE_NAME)))
}

const KEEPING_THE_WORKTREE: &str = "keeping the worktree";

/// A row write's own failure, kept whole.
pub(crate) type RowWriteError = Box<dyn Error + Send + Sync>;

/// The writes a move aside makes to the kept copy's row, each before what it names is made.
pub(crate) trait KeptCopyRowWrites: Sync {
    /// Writes the row naming the kept folder and the pins; runs before either is made. Fails with
    /// the write's failure.
    fn record_pending(&self) -> impl Future<Output = Result<(), RowWriteError>> + Send;

    /// Fills in what the copy records; runs before the tree moves. Fails with the write's failure.
    fn record_state(
        &self,
        state: &KeptWorktreeState,
    ) -> impl Future<Output = Result<(), RowWriteError>> + Send;

    /// Deletes the row of a move that failed, once everything the row lists is gone. Fails with
    /// the write's failure.
    fn forget_pending(&self) -> impl Future<Output = Result<(), RowWriteError>> + Send;
}

/// The git runner a kept copy's reads and pins run through, at the project's place, and where its
/// folder moves report.
#[derive(Clone, Copy)]
pub(crate) struct KeptCopyTools<'a> {
    /// The one git runner.
    pub(crate) git: &'a GitRunner,
    /// Where the project lives, which every git call runs at.
    pub(crate) place: Option<&'a Place>,
    /// Where a copy across volumes reports, and the names in use it holds.
    pub(crate) folder_moves: FolderMoveTools<'a>,
}

/// A tree to move aside and where its kept copy goes.
#[derive(Clone, Copy)]
pub(crate) struct WorktreeAside<'a> {
    /// The checkout verified against the mounted repository before stopping its file watch.
    pub(crate) source: &'a WorktreeSource,
    /// The tree's folder.
    pub(crate) tree_folder: &'a Path,
    /// The kept copy's folder, made by the move.
    pub(crate) kept_folder: &'a Path,
    /// The kept copy, whose id names its pins.
    pub(crate) removed_worktree_id: &'a RemovedWorktreeId,
    /// The removal as a copy across volumes reports it, its figures left for the copy to fill.
    pub(crate) copy: &'a WorktreeCopy,
}

/// What a tree's kept copy records about it, known before the folder moves.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeptWorktreeState {
    /// The commit HEAD named.
    pub(crate) head_commit: GitObjectId,
    /// The branch HEAD named, or in a rebase the branch being rebased; `None` while detached.
    pub(crate) branch: Option<String>,
    /// Git's record of the tree in the repository, as git named it from inside the live tree.
    pub(crate) record_folder: PathBuf,
}

/// A tree moved aside, whose record and payload refs the caller removes once the move is kept,
/// with its undo.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct MovedAsideWorktree {
    /// What the kept copy records.
    pub(crate) state: KeptWorktreeState,
    /// The original folder to claim again on undo.
    pub(crate) tree_folder: PathBuf,
    /// The folder holding the saved tree and record.
    pub(crate) kept_folder: PathBuf,
    /// The live registration to compare when returning this checkout.
    pub(crate) registered: RegisteredWorktree,
    /// The pending row whose move and undo must settle before repair.
    pub(crate) removed_worktree_id: RemovedWorktreeId,
    identity: CopyIdentity,
    copy: WorktreeCopy,
}

/// One step of keeping a tree's saved state that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeepStepError {
    /// The kept copy's row could not be written.
    #[error("the kept copy's row could not be written")]
    Row(#[source] RowWriteError),
    /// A watch could not be stopped before the move.
    #[error("{}", file_watch_stop_message(.0))]
    FileWatch(#[source] GitError),
    /// The kept folder could not be made.
    #[error("the kept folder could not be made")]
    KeptFolder(#[source] io::Error),
    /// git's record of the tree could not be read.
    #[error("git's record of the worktree could not be read")]
    Record(#[source] LinkedTreeRecordError),
    /// The tree has no record of its own in the repository.
    #[error("the worktree has no record of its own in the repository")]
    NoOwnRecord,
    /// A read or a keep of the saved state failed.
    #[error(transparent)]
    State(SavedStateError),
    /// The commits the saved state names could not be pinned.
    #[error("the kept copy's commits could not be pinned")]
    Pins(#[source] GitError),
    /// git's record of the tree could not be listed for its copy.
    #[error("git's record of the worktree could not be listed")]
    RecordListing(#[source] io::Error),
    /// git's record of the tree could not be copied.
    #[error("git's record of the worktree could not be copied")]
    RecordCopy(#[source] TreeCopyError),
    /// A Git writer held a temporary lock while the record was being copied.
    #[error("git's worktree record is locked for writing")]
    RecordLocked,
    /// A record contained a link or a special file.
    #[error("git's worktree record contains a link or a special file")]
    InvalidRecord,
    /// Reading the copied record or its refs failed.
    #[error("git's copied worktree record could not be checked")]
    RecordWalk(#[source] ignore::Error),
    /// The blocking task that copied the record ended before it finished.
    #[error("the copy of git's record ended before it finished")]
    Interrupted(#[source] JoinError),
}

/// Why a move aside failed before the tree moved, or the move refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeepFailure {
    /// A step of keeping the saved state failed.
    #[error(transparent)]
    Steps(#[from] SettleFailures<KeepStepError>),
    /// The kept copy's state could not be recorded on its row.
    #[error("the kept copy's state could not be recorded")]
    RecordState(#[source] RowWriteError),
    /// The worktree's index changed or could not be locked and checked before moving.
    #[error("the worktree's staging area could not be kept")]
    Index(#[source] io::Error),
    /// The live refs no longer match the copied state or could not be read.
    #[error(transparent)]
    Refs(#[from] SavedStateError),
    /// Only the repair can tell where the tree stands after a worker stopped mid-move.
    #[error("the worktree move ended before it reported its outcome")]
    Interrupted(#[source] JoinError),
    /// The original is still protected under the pending row's id.
    #[error("the original worktree could not take its name back")]
    Unresolved(#[source] io::Error),
    /// The tree did not move; [`FolderMoveError::Held`] is a program holding a file in it open.
    #[error(transparent)]
    Move(#[from] FolderMoveError),
}

/// Why cleaning up after a failed move aside failed; the row stays for the repair.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeptCopyCleanupError {
    /// The tree stayed in place but the index lock could not be released.
    #[error("git's index lock could not be released")]
    IndexLock(#[source] io::Error),
    /// The kept copy could not be deleted.
    #[error(transparent)]
    Delete(#[from] KeptCopyDeleteError),
    /// The pending row could not be deleted.
    #[error("the kept copy's pending row could not be deleted")]
    ForgetPending(#[source] RowWriteError),
}

/// Why a tree was not moved aside.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MoveAsideError {
    /// The distribution could not complete the move.
    #[error(transparent)]
    Distribution(io::Error),
    /// It failed before the tree moved, or the move refused: what it made is removed and its row
    /// deleted, unless that cleanup failed too, whose failures it carries.
    #[error(transparent)]
    Failed(Box<CleanupFailures<KeepFailure, KeptCopyCleanupError>>),
    /// The tree was copied whole into the kept folder across volumes, but the original could not
    /// be removed completely: both are kept, and nothing was deleted to undo it.
    #[error(
        "the worktree was copied whole to its kept place, but the original could not be removed \
         completely; both are kept"
    )]
    Incomplete(#[source] io::Error),
}

/// One part of a kept copy's deletion that failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeptCopyPartError {
    /// The pins could not be deleted.
    #[error("the kept copy's pins could not be deleted")]
    Pins(#[source] GitError),
    /// The kept folder could not be removed.
    #[error("the kept folder could not be removed")]
    Folder(#[source] io::Error),
}

/// Why a kept copy was not deleted; a second call finishes one that failed part way.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeptCopyDeleteError {
    /// The kept tree could not be taken off its name; nothing was deleted.
    #[error("the kept tree could not be taken off its name")]
    TreeRename(#[source] io::Error),
    /// The pins or the folder could not be deleted.
    #[error(transparent)]
    Parts(#[from] SettleFailures<KeptCopyPartError>),
}

/// Why a moved-aside tree was not put back where it was.
#[derive(Debug, thiserror::Error)]
pub(crate) enum KeptCopyUndoError {
    /// The tree did not move back.
    #[error("the worktree could not be moved back")]
    Move(#[source] FolderMoveError),
    /// The tree is back, but its kept copy could not be deleted.
    #[error(transparent)]
    Delete(#[from] KeptCopyDeleteError),
}

/// Moves a tree aside whole into its kept folder, as the module describes. Fails with
/// [`MoveAsideError::Incomplete`] with both kept, and otherwise with [`MoveAsideError::Failed`],
/// having removed what it made and then its row, which stays when that cleanup fails; a move a
/// program's open file refused is [`KeepFailure::Move`] of [`FolderMoveError::Held`].
pub(crate) async fn move_worktree_aside(
    tools: KeptCopyTools<'_>,
    aside: WorktreeAside<'_>,
    row_writes: &(impl KeptCopyRowWrites + ReturnRegistration),
) -> Result<MovedAsideWorktree, MoveAsideError> {
    let mut is_pending_written = false;
    let mut claimed = None;
    let kept = keep_saved_state(
        tools,
        aside,
        row_writes,
        &mut is_pending_written,
        &mut claimed,
    )
    .await;
    let mut cleanup_failures = Vec::new();
    let failure = match kept {
        Err(failures) => KeepFailure::Steps(failures),
        Ok(mut kept) => {
            if let Err(failure) = row_writes.record_state(&kept.state).await {
                KeepFailure::RecordState(failure)
            } else if let Err(failure) =
                move_with_kept_index(tools, aside, &mut kept, &mut cleanup_failures, row_writes)
                    .await
            {
                // Both copies stand, so nothing of either is deleted.
                if let KeepFailure::Move(FolderMoveError::Incomplete(source)) = failure {
                    return Err(MoveAsideError::Incomplete(source));
                }
                failure
            } else {
                return Ok(MovedAsideWorktree {
                    state: kept.state,
                    tree_folder: aside.tree_folder.to_path_buf(),
                    kept_folder: aside.kept_folder.to_path_buf(),
                    registered: aside.source.registered.clone(),
                    identity: kept.identity,
                    removed_worktree_id: *aside.removed_worktree_id,
                    copy: aside.copy.clone(),
                });
            }
        }
    };
    // An interrupted move or a protected original may still need the only copy and its row.
    if is_pending_written
        && !matches!(
            failure,
            KeepFailure::Interrupted(_) | KeepFailure::Unresolved(_)
        )
    {
        if let Some((identity, common)) = claimed {
            if let Err(error) = delete_kept_copy(
                tools.git,
                tools.place,
                aside.kept_folder,
                Some(&common),
                aside.removed_worktree_id,
                KeptDeletion::Pending(Some(identity.folder)),
            )
            .await
            {
                cleanup_failures.push(KeptCopyCleanupError::Delete(error));
            }
        }
        if cleanup_failures.is_empty()
            && let Err(error) = row_writes.forget_pending().await
        {
            cleanup_failures.push(KeptCopyCleanupError::ForgetPending(error));
        }
    }
    Err(MoveAsideError::Failed(Box::new(CleanupFailures::new(
        failure,
        cleanup_failures,
        "moving the worktree aside",
    ))))
}

enum MoveStep {
    Moved,
    CrossesVolumes,
    VerifyOriginal(Box<CopyIdentity>, Option<WorktreeCopyReport>),
}

// Never hold Git's lock over a recursive copy or removal. A copy remains under its temporary
// name until a second comparison under a fresh lock authorizes both renames.
async fn move_with_kept_index(
    tools: KeptCopyTools<'_>,
    aside: WorktreeAside<'_>,
    saved: &mut KeptSavedState,
    cleanup_failures: &mut Vec<KeptCopyCleanupError>,
    returns: &impl ReturnRegistration,
) -> Result<(), KeepFailure> {
    let mut staged = None;
    loop {
        match place_under_lock(tools, aside, saved, staged, cleanup_failures).await? {
            MoveStep::Moved => return Ok(()),
            MoveStep::CrossesVolumes => {
                let identity = saved.identity;
                let kept = aside.kept_folder.to_owned();
                let (copy, identity) = prepare_copy(
                    tools.folder_moves,
                    aside.tree_folder,
                    &aside.kept_folder.join(KEPT_TREE_ENTRY),
                    aside.copy.clone(),
                    *aside.removed_worktree_id,
                    identity.original,
                    move |stage| identity.staging(&kept, stage),
                )
                .await?;
                let path = copy.path.clone();
                let task = tokio::task::spawn_blocking(move || identity.with_copy(&path));
                saved.identity = joined(task.await).map_err(KeepFailure::Index)?;
                staged = Some(copy);
            }
            MoveStep::VerifyOriginal(published, _report) => {
                saved.identity = *published;
                return saved
                    .original
                    .finish_copy(tools, aside, saved, returns)
                    .await;
            }
        }
    }
}

// The worker owns the lock through the rename, even if the caller disconnects after queuing it.
// A split index names its shared base by content id, so the primary index bytes identify both.
async fn place_under_lock(
    tools: KeptCopyTools<'_>,
    aside: WorktreeAside<'_>,
    saved: &KeptSavedState,
    staged: Option<HeldLeftover>,
    cleanup_failures: &mut Vec<KeptCopyCleanupError>,
) -> Result<MoveStep, KeepFailure> {
    let live = saved.state.record_folder.clone();
    let kept = aside.kept_folder.join(KEPT_RECORD_ENTRY);
    let from = aside.tree_folder.to_path_buf();
    let folder = aside.kept_folder.to_path_buf();
    let to = aside.kept_folder.join(KEPT_TREE_ENTRY);
    let original = saved.original;
    let identity = saved.identity;
    let id = *aside.removed_worktree_id;
    let index = live.join(INDEX_FILE_NAME);
    let lock = joined(tokio::task::spawn_blocking(move || IndexLock::take(&index)).await)
        .map_err(KeepFailure::Index)?;
    // A branch tip can move without an index write. Git also resolves packed refs and
    // reftables, where the copied HEAD file alone does not name the branch or its commit.
    let (owner, refs) = tokio::join!(
        require_owner(&from, &from, &live),
        read_head_refs(tools.git, tools.place, &from),
    );
    let refs = refs.and_then(|head| {
        if head == saved.head {
            Ok(())
        } else {
            Err(SavedStateError::Unexpected(
                "the worktree's HEAD, branch or previous commit changed while it was being kept",
            ))
        }
    });
    let (moved, released) = tokio::task::spawn_blocking(move || {
        let moved = (|| -> Result<MoveStep, KeepFailure> {
            refs?;
            owner.map_err(KeepFailure::Index)?;
            let expected = staged.as_ref().map_or(&from, |copy| &copy.path);
            identity
                .require_copy(&folder, expected, &live)
                .map_err(KeepFailure::Index)?;
            require_record(&live, &kept).map_err(KeepFailure::Index)?;
            original.require(&from, &live).map_err(KeepFailure::Index)?;
            lock.require_owned().map_err(KeepFailure::Index)?;
            if let Some(copy) = staged {
                let pending = pending_original(&from, id);
                rename_without_replacing(&copy.path, &to).map_err(FolderMoveError::Rename)?;
                identity
                    .require_copy(&folder, &to, &live)
                    .map_err(KeepFailure::Unresolved)?;
                original
                    .require(&from, &live)
                    .map_err(FolderMoveError::Incomplete)?;
                lock.require_owned().map_err(FolderMoveError::Incomplete)?;
                rename_without_replacing(&from, &pending).map_err(FolderMoveError::Incomplete)?;
                let published = identity
                    .published(&folder, &to)
                    .map_err(KeepFailure::Unresolved)?;
                Ok(MoveStep::VerifyOriginal(Box::new(published), copy.report))
            } else if did_rename(rename_without_replacing(&from, &to))? {
                identity
                    .require_copy(&folder, &to, &live)
                    .map_err(KeepFailure::Unresolved)?;
                if let Err(error) = original.require(&to, &live) {
                    if let Err(restore) = rename_without_replacing(&to, &from) {
                        let failure = CleanupFailures::new(
                            error,
                            vec![restore],
                            "checking the moved worktree",
                        );
                        return Err(KeepFailure::Unresolved(failure.into_io_error()));
                    }
                    return Err(KeepFailure::Index(error));
                }
                Ok(MoveStep::Moved)
            } else {
                Ok(MoveStep::CrossesVolumes)
            }
        })();
        (moved, lock.release())
    })
    .await
    .map_err(KeepFailure::Interrupted)?;
    if let Err(error) = released {
        match &moved {
            Ok(MoveStep::CrossesVolumes) => {
                cleanup_failures.push(KeptCopyCleanupError::IndexLock(error));
                return Err(KeepFailure::Index(io::Error::other(
                    "git's index lock could not be released before copying the worktree",
                )));
            }
            Ok(_) | Err(KeepFailure::Move(FolderMoveError::Incomplete(_))) => {
                // The tree moved or was copied whole. Never discard that copy.
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "git's index lock could not be released after keeping a worktree"
                );
            }
            Err(_) => cleanup_failures.push(KeptCopyCleanupError::IndexLock(error)),
        }
    }
    moved
}

/// Deletes a kept copy for good: first takes its tree off the kept tree's name, so a deletion that
/// fails part way never leaves a partial tree that reads as whole, then deletes its pins, in the
/// repository whose git common folder is `common_folder` when one is known, and its folder at
/// once. Any part already gone is no failure, so a second call finishes one that failed part way.
/// Fails with the rename's failure, deleting nothing, or with the parts' failures.
pub(crate) async fn delete_kept_copy(
    git: &GitRunner,
    place: Option<&Place>,
    kept_folder: &Path,
    common_folder: Option<&Path>,
    removed_worktree_id: &RemovedWorktreeId,
    deletion: KeptDeletion,
) -> Result<(), KeptCopyDeleteError> {
    let claim = deletion
        .begin(kept_folder, *removed_worktree_id)
        .await
        .map_err(KeptCopyDeleteError::TreeRename)?;
    let pins_deleted = async {
        match common_folder {
            Some(common_folder) => delete_pins(git, place, common_folder, removed_worktree_id)
                .await
                .map_err(KeptCopyPartError::Pins),
            None => Ok(()),
        }
    };
    let folder_removed = async {
        match claim {
            Some(claim) => claim
                .remove(kept_folder)
                .await
                .map_err(KeptCopyPartError::Folder),
            None => Ok(()),
        }
    };
    settle_all(
        tokio::join!(pins_deleted, folder_removed),
        "deleting the kept copy",
    )?;
    Ok(())
}

/// The kept copy's size on disk: every file under `kept_folder`, a file hard-linked twice counted
/// once. Fails with the walk's failure.
pub(crate) async fn measure_kept_copy(kept_folder: &Path) -> Result<u64, FileSizeWalkError> {
    let kept_folder = kept_folder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let root = HeldFolder::open_stored(&kept_folder, &kept_folder).map_err(|source| {
            FileSizeWalkError::Entry {
                path: kept_folder.clone(),
                source,
            }
        })?;
        sum_file_sizes(&kept_folder, &root, HardLinkCount::OncePerFile)
    })
    .await
    .map_err(FileSizeWalkError::Interrupted)?
}

// What the saved-state steps kept, for the row and the move.
struct KeptSavedState {
    state: KeptWorktreeState,
    original: Original,
    identity: CopyIdentity,
    // The live HEAD may be detached while the row names the branch being rebased.
    head: HeadRefs,
}

// Each stage settles before a failure is answered. Cleanup needs the pending row separately
// from the folder claim, because an existing directory must never be taken on a failed keep.
async fn keep_saved_state(
    tools: KeptCopyTools<'_>,
    aside: WorktreeAside<'_>,
    row_writes: &impl KeptCopyRowWrites,
    is_pending_written: &mut bool,
    claimed: &mut Option<(CopyIdentity, PathBuf)>,
) -> Result<KeptSavedState, SettleFailures<KeepStepError>> {
    let KeptCopyTools { git, place, .. } = tools;
    let WorktreeAside {
        tree_folder,
        kept_folder,
        removed_worktree_id,
        ..
    } = aside;

    let watch_read = async {
        FileWatch::for_git(git, place)
            .await
            .map_err(KeepStepError::FileWatch)
    };
    let head_read = async {
        read_head_refs(git, place, tree_folder)
            .await
            .map_err(KeepStepError::State)
    };
    let settings_read = async {
        RepositoryStoreSettings::read(git, place, tree_folder)
            .await
            .map_err(KeepStepError::State)
    };
    let (watch, head, settings) = settle_all(
        tokio::join!(watch_read, head_read, settings_read),
        KEEPING_THE_WORKTREE,
    )?;
    // Recheck the registration in the pending write after the reads above. The
    // checkout check and stop share one owning process, even across a guest reconnect.
    row_writes
        .record_pending()
        .await
        .map_err(KeepStepError::Row)
        .map_err(SettleFailures::One)?;
    *is_pending_written = true;
    let (record_folder, original) = aside
        .source
        .recheck(tree_folder)
        .await
        .map_err(SettleFailures::One)?;
    if let Some(watch) = watch {
        watch
            .stop(tree_folder, &record_folder)
            .await
            .map_err(KeepStepError::FileWatch)
            .map_err(SettleFailures::One)?;
    }
    let common_folder = common_folder_of_record(&record_folder)
        .expect("a linked tree's record sits two folders below its common folder")
        .to_path_buf();
    let identity = original
        .claim(kept_folder, *removed_worktree_id)
        .await
        .map_err(KeepStepError::KeptFolder)
        .map_err(SettleFailures::One)?;
    *claimed = Some((identity, common_folder.clone()));

    let kept_record = kept_folder.join(KEPT_RECORD_ENTRY);
    // The branch's commit is read before the copy and again after it, so a commit landing between
    // the two refuses the keep rather than pinning a commit the kept index was not made on. A
    // detached HEAD names its commit in its own file, so its first read stands as the one before.
    let record_copied = async {
        let before = if head.branch.is_some() {
            read_tree_head_commit(git, place, tree_folder)
                .await
                .map_err(KeepStepError::State)?
        } else {
            head.commit.clone()
        };
        copy_record(original, tree_folder, &record_folder, &kept_record).await?;
        Ok::<_, KeepStepError>(before)
    };
    let ref_store_kept = async {
        match settings.ref_store_payload(&common_folder) {
            Some(payload) => keep_ref_store(&payload, &record_folder, kept_folder)
                .await
                .map_err(KeepStepError::State),
            None => Ok::<_, KeepStepError>(None),
        }
    };
    let (head_before_copy, ref_store) = settle_all(
        tokio::join!(record_copied, ref_store_kept),
        KEEPING_THE_WORKTREE,
    )?;
    let copied = kept_folder.to_path_buf();
    let identity = tokio::task::spawn_blocking(move || {
        check_record_copy(&copied)?;
        let mut captured = identity;
        if let Some((path, refs)) = ref_store {
            if identity::ChildFolderIdentity::read(&path).map_err(KeepStepError::RecordListing)?
                != refs
            {
                return Err(KeepStepError::InvalidRecord);
            }
            captured.refs = Some(refs);
            captured
                .update(&copied, &identity)
                .map_err(KeepStepError::KeptFolder)?;
        }
        Ok(captured)
    })
    .await
    .map_err(|failure| SettleFailures::One(KeepStepError::Interrupted(failure)))?
    .map_err(SettleFailures::One)?;

    // HEAD and the state files are read from the copy, so the pins and the row match what is kept.
    let head_commit =
        read_kept_head_commit(git, place, tree_folder, &kept_record, &head_before_copy)
            .await
            .map_err(|failure| SettleFailures::One(KeepStepError::State(failure)))?;
    let pins_written = async {
        let pins = read_state_pins(&kept_record, head_commit.clone(), head.orig_head.clone())
            .await
            .map_err(KeepStepError::State)?;
        write_pins(git, place, &common_folder, removed_worktree_id, &pins)
            .await
            .map_err(KeepStepError::Pins)
    };
    let branch_read = async {
        read_kept_branch(&kept_record, head.branch.clone())
            .await
            .map_err(KeepStepError::State)
    };
    let missing_read = async {
        list_index_objects_missing_from_head(
            git,
            place,
            tree_folder,
            &common_folder,
            &kept_record,
            &head_commit,
        )
        .await
        .map_err(KeepStepError::State)
    };
    let ((), branch, missing_from_head) = settle_all(
        tokio::join!(pins_written, branch_read, missing_read),
        KEEPING_THE_WORKTREE,
    )?;
    let objects_packed = async {
        let objects_folder = kept_folder.join(KEPT_OBJECTS_ENTRY);
        pack_objects(git, place, tree_folder, &objects_folder, &missing_from_head)
            .await
            .map_err(KeepStepError::State)
    };
    let lfs_objects_kept = async {
        let lfs_store = settings.lfs_store(&common_folder);
        keep_lfs_objects(
            git,
            place,
            tree_folder,
            &lfs_store,
            kept_folder,
            &missing_from_head,
        )
        .await
        .map_err(KeepStepError::State)
    };
    settle_all(
        tokio::join!(objects_packed, lfs_objects_kept),
        KEEPING_THE_WORKTREE,
    )?;
    Ok(KeptSavedState {
        identity,
        original,
        head: HeadRefs {
            commit: head_commit.clone(),
            ..head
        },
        state: KeptWorktreeState {
            head_commit,
            branch,
            record_folder,
        },
    })
}

// Copies each entry of git's record of the tree into `kept_record`, but those it leaves out, cloned
// where the volume can.
async fn copy_record(
    original: Original,
    tree: &Path,
    record_folder: &Path,
    kept_record: &Path,
) -> Result<(), KeepStepError> {
    let tree = tree.to_path_buf();
    let (record_folder, kept_record) = (record_folder.to_path_buf(), kept_record.to_path_buf());
    tokio::task::spawn_blocking(move || {
        original
            .require(&tree, &record_folder)
            .map_err(KeepStepError::RecordListing)?;
        fs::create_dir(&kept_record).map_err(KeepStepError::RecordListing)?;
        for entry in fs::read_dir(&record_folder).map_err(KeepStepError::RecordListing)? {
            let entry = entry.map_err(KeepStepError::RecordListing)?;
            let name = entry.file_name();
            if is_writer_lock(&name) {
                return Err(KeepStepError::RecordLocked);
            }
            if omitted_record_name(&record_folder, &name)
                .map_err(KeepStepError::RecordListing)?
                .is_some()
            {
                continue;
            }
            let copy = kept_record.join(&name);
            copy_tree(&entry.path(), &copy, TreeCopyPolicy::IntoEmpty, None)
                .map_err(KeepStepError::RecordCopy)?;
        }
        Ok(())
    })
    .await
    .map_err(KeepStepError::Interrupted)?
}

// At this point only the copied record and optional refs payload are present. Reject writer
// locks at any depth, including in a reftable. Git's persistent `locked` flag is kept.
fn check_record_copy(kept_folder: &Path) -> Result<(), KeepStepError> {
    // Make the claim durable before recording the move, after cleanup has learned its identity.
    sidekicks_platforms::flush_folder(kept_folder).map_err(KeepStepError::KeptFolder)?;
    let entries = WalkBuilder::new(kept_folder)
        .standard_filters(false)
        .follow_links(false)
        .build();
    for entry in entries {
        let entry = entry.map_err(KeepStepError::RecordWalk)?;
        if !entry
            .file_type()
            .is_some_and(|kind| kind.is_dir() || kind.is_file())
        {
            return Err(KeepStepError::InvalidRecord);
        }
        if is_writer_lock(entry.file_name()) {
            return Err(KeepStepError::RecordLocked);
        }
    }
    Ok(())
}

fn is_writer_lock(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    let suffix = INDEX_LOCK_SUFFIX.as_bytes();
    bytes[bytes.len().saturating_sub(suffix.len())..].eq_ignore_ascii_case(suffix)
}

#[cfg(test)]
mod tests;
