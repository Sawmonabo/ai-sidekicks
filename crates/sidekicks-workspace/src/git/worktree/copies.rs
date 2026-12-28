//! Worktree files, Git records and copy names belong to the distribution. Each operation runs
//! the same code as a native move, with the kept copy's row writes acknowledged by Windows.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_contracts::worktree::lifecycle::{RemovedWorktreeId, WorktreeState};
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::error_description::describe_error;

use super::claims::KeptCopyClaims;
use super::copy_progress::WorktreeCopiesUnderWay;
use super::kept_copy::folder_move::{
    FolderMoveError, FolderMoveTools, list_leftover_copies, remove_interrupted_copy,
};
use super::kept_copy::original::{DiscardLocation, WorktreeSource, recover_discard};
use super::kept_copy::{
    KeepFailure, KeptCopyTools, KeptDeletion, MoveAsideError, MovedAsideWorktree, WorktreeAside,
    delete_kept_copy, measure_kept_copy, move_worktree_aside,
};
use super::naming::{is_named_worktree_folder, worktrees_folder};
use super::path_holds::PathHolds;
use super::put_back::placement::CleanupSource;
use super::put_back::undo::undo_put_back;
use super::put_back::{PutBackMark, PutBackTools, require_sound_restored_tree};
use super::reads::common_folder_of_record;
use super::removed_store::restore::place_kept_tree;
use super::removed_store::rollback::ReturningTree;
use super::removed_store::rows::{KeptCopyMount, RemovedWorktreeRow};
use super::removed_store::{
    PendingKeptCopy, RemovedWorktreeStore, is_kept_folder, kept_folder_for_tree,
};
use super::risks::{RiskRead, local_file_risks};
use super::service::cleanup::{Approval, CleanupStep, remove_record_and_folder};
use super::staged_changes::StagedChangesWorktree;
use super::stale_record::{KeptRecord, StaleRecordTools, remove_stale_record_and_refs};
use super::tree_records::hold_records;
use super::tree_records::links::{Transfer, locked_pair};
use super::tree_records::ownership::{RegisteredWorktree, RegistrationRead, read_registration};
use super::tree_records::publication::{IssuedLink, Permit};
use super::unfinished_discards::UnfinishedKeptWorktree;
use crate::git::process::{GIT_COMMAND_TIMEOUT, GitRunner};
use crate::wsl::{Request, Work, distribution_place, require_absolute};

mod records;
pub(crate) use records::{Desktop, Row, exchange};

static NAMES: LazyLock<Arc<PathHolds>> = LazyLock::new(Arc::default);

/// Operations addressed to the distribution holding the original tree.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Check whether the path resolves on this filesystem.
    Exists(PathBuf),
    /// Read local changes, ignored entries and submodule data before removal.
    FileRisks(PathBuf, RiskRead),
    /// Fingerprint a failed setup when the checkout can account for all its data.
    SetupDigest(PathBuf),
    /// Bind cleanup to the current checkout and Git record.
    SelectCleanup(Box<WorktreeSource>, PathBuf),
    /// Run the selected cleanup step, requesting approval for merged worktrees.
    Clean(Box<CleanupSource>, PathBuf, CleanupStep, bool),
    /// Count bytes in the kept folder, counting each hard-linked file once.
    Measure(PathBuf),
    /// Delete the kept copy under the specified ownership checks.
    Delete(PathBuf, Option<PathBuf>, RemovedWorktreeId, KeptDeletion),
    /// Check that Git can use a restored worktree.
    Verify(PathBuf),
    /// Create a detached checkout for reviewing staged changes.
    OpenStaged(PathBuf),
    /// Remove the detached review checkout and its Git records.
    CloseStaged(PathBuf, PathBuf),
    /// List interrupted copies, excluding those still in progress.
    Leftovers,
    /// Remove a staging folder only if its kept copy still claims it.
    RemoveLeftover(PathBuf),
    /// Read a linked checkout for comparison or registration.
    Registration(PathBuf, RegistrationRead),
    /// Verify both Git links and the lock reason after an interrupted add.
    LockedPair(PathBuf, PathBuf, PathBuf, String),
    /// Repair links while rebuilding an interrupted move.
    RebuildLink(Box<Transfer>),
    /// Transfer the links with desktop approval, resuming a prior write if supplied.
    Relink(Box<Transfer>, Option<Box<IssuedLink>>),
    /// Verify the registered checkout and capture its current removal source.
    Identify(PathBuf, RegisteredWorktree),
    /// Move the worktree aside after recording the discard and its saved state.
    Keep(
        PathBuf,
        PathBuf,
        RemovedWorktreeId,
        WorktreeCopy,
        Box<WorktreeSource>,
    ),
    /// Return a moved checkout and renew its registration if needed.
    UndoKeep(Box<MovedAsideWorktree>),
    /// Locate both trees and return any unverified original after interruption.
    RecoverDiscard(
        PathBuf,
        PathBuf,
        RemovedWorktreeId,
        Option<PathBuf>,
        Option<RegisteredWorktree>,
    ),
    /// Place a kept checkout on its mount and record the restored tree.
    Restore(Box<(RemovedWorktreeRow, KeptCopyMount)>),
    /// Roll back a marked placement while preserving its kept copy.
    UndoRestore(PutBackMark, WorktreeCopy),
    /// Retire the old Git record and refs still owned by a completed discard.
    RemoveStale {
        /// The discard that claimed the copy.
        id: RemovedWorktreeId,
        /// The folder containing the saved checkout and its ownership claim.
        kept: PathBuf,
        /// The original linked worktree record in the common Git directory.
        record: PathBuf,
        /// The checkout path before the discard.
        original: PathBuf,
        /// Whether to release unmarked reservations left by an interrupted restore.
        clear_names: bool,
    },
}

#[derive(Serialize, Deserialize)]
enum Kept {
    Moved(Box<MovedAsideWorktree>),
    Incomplete(String),
    Held(String),
}

/// Moves a tree only after the database owner confirms both intent writes.
pub(crate) async fn keep(
    store: &RemovedWorktreeStore,
    place: &WslPlace,
    aside: WorktreeAside<'_>,
    pending: &PendingKeptCopy<'_>,
) -> Result<MovedAsideWorktree, MoveAsideError> {
    let task = Task::Keep(
        aside.tree_folder.into(),
        aside.kept_folder.into(),
        *aside.removed_worktree_id,
        aside.copy.clone(),
        Box::new(aside.source.clone()),
    );
    match exchange(store, place, task, Row::Keeping(pending))
        .await
        .map_err(MoveAsideError::Distribution)?
    {
        Kept::Moved(moved) => Ok(*moved),
        Kept::Incomplete(error) => Err(MoveAsideError::Incomplete(io::Error::other(error))),
        Kept::Held(error) => Err(MoveAsideError::Failed(Box::new(CleanupFailures::new(
            KeepFailure::Move(FolderMoveError::Held(io::Error::other(error))),
            Vec::new(),
            "moving the worktree",
        )))),
    }
}

/// A maintenance pass leaves an inactive distribution's work for its next pass.
pub(crate) fn is_available(git: &GitRunner, place: Option<&Place>) -> bool {
    distribution_place(place).is_none_or(|distribution| wsl::is_live(git.spawner(), distribution))
}

/// Reads an existing name with the same link-following behavior as a local folder check.
pub(crate) async fn exists(
    git: &GitRunner,
    place: Option<&Place>,
    path: &Path,
) -> io::Result<bool> {
    match distribution_place(place) {
        Some(place) => request(git, place, Task::Exists(path.into())).await,
        None => tokio::fs::try_exists(path).await,
    }
}

/// Resolves the pending original on its own disk before reporting the presence of the
/// complete copy and the live tree. Fails on invalid names, a new claim or a failed read.
pub(crate) async fn recover(
    store: &RemovedWorktreeStore,
    root: &Path,
    unfinished: &UnfinishedKeptWorktree,
) -> io::Result<DiscardLocation> {
    let tree = Path::new(unfinished.original_path.as_str());
    let kept = Path::new(unfinished.kept_folder.as_str());
    let id = unfinished.removed_worktree_id;
    let record = unfinished
        .record_folder
        .as_ref()
        .map(|path| Path::new(path.as_str()));
    let registered = unfinished.registered.as_ref();
    let returns = ReturningTree {
        store,
        id,
        prior: registered,
        place: unfinished.place.as_ref(),
        state: unfinished
            .worktree
            .as_ref()
            .map_or(WorktreeState::Retired, |tree| tree.state),
    };
    if let Some(place) = distribution_place(unfinished.place.as_ref()) {
        let task = Task::RecoverDiscard(
            tree.into(),
            kept.into(),
            id,
            record.map(Path::to_path_buf),
            registered.cloned(),
        );
        return exchange(store, place, task, Row::Returning(returns)).await;
    }
    check_discard(root, tree, kept, id)?;
    Box::pin(recover_discard(
        tree, kept, id, record, registered, &returns,
    ))
    .await
}

/// Performs one worktree operation that requires no database callbacks.
pub(crate) async fn request<T: DeserializeOwned>(
    git: &GitRunner,
    place: &WslPlace,
    task: Task,
) -> io::Result<T> {
    let checks_files = matches!(
        task,
        Task::FileRisks(..) | Task::Clean(..) | Task::SetupDigest(..)
    );
    let request = Request(Work::Copies(task));
    if checks_files {
        // The guest runs Git against its own live index. Leave room for the
        // command and transport, and close the stream on timeout or cancellation.
        let bound = GIT_COMMAND_TIMEOUT + wsl::CALL_DEADLINE;
        return tokio::time::timeout(bound, async {
            git.guest_stream(place, &request).await?.read_reply().await
        })
        .await?;
    }
    git.guest_read(place, &request).await
}

fn tools<'a>(git: &'a GitRunner, copies: &'a WorktreeCopiesUnderWay) -> KeptCopyTools<'a> {
    KeptCopyTools {
        git,
        place: None,
        folder_moves: FolderMoveTools {
            copies,
            names_in_use: &NAMES,
        },
    }
}

fn check_tree(root: &Path, path: &Path) -> io::Result<()> {
    if !is_named_worktree_folder(root, path) {
        return Err(io::Error::other("invalid worktree folder"));
    }
    Ok(())
}

fn check_kept(root: &Path, path: &Path) -> io::Result<()> {
    if !is_kept_folder(root, path) {
        return Err(io::Error::other("invalid kept worktree folder"));
    }
    Ok(())
}

fn check_discard(root: &Path, tree: &Path, kept: &Path, id: RemovedWorktreeId) -> io::Result<()> {
    check_tree(root, tree)?;
    if kept != kept_folder_for_tree(tree, None, &id) {
        return Err(io::Error::other(
            "the kept folder does not belong to this worktree",
        ));
    }
    Ok(())
}

/// Runs a single operation on the distribution's filesystem, sharing active names across streams.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let root = worktrees_folder(&crate::wsl::folders::home(git.spawner())?);
    match task {
        Task::Exists(path) => {
            require_absolute(&path)?;
            stream.reply(&tokio::fs::try_exists(path).await?).await
        }
        Task::FileRisks(tree, read) => {
            // The switcher also lists linked worktrees outside the managed folder.
            require_absolute(&tree)?;
            let risks = local_file_risks(git, &tree, read)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&risks).await
        }
        Task::Verify(tree) => {
            check_tree(&root, &tree)?;
            let outcome = require_sound_restored_tree(git, None, &tree)
                .await
                .map_err(|failure| describe_error(&failure));
            stream.reply(&outcome).await
        }
        Task::SetupDigest(tree) => {
            check_tree(&root, &tree)?;
            let digest = super::risks::setup_digest(git, None, &tree)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&digest).await
        }
        Task::SelectCleanup(source, tree) => {
            check_tree(&root, &tree)?;
            require_absolute(&source.registered.common)?;
            require_absolute(&source.record)?;
            stream
                .reply(&CleanupSource::select(*source, tree).await?)
                .await
        }
        Task::Clean(cleanup, tree, step, merged) => {
            check_tree(&root, &tree)?;
            require_absolute(&cleanup.source.registered.common)?;
            require_absolute(&cleanup.source.record)?;
            if merged {
                tokio::time::timeout(wsl::CALL_DEADLINE, stream.read_reply::<()>()).await??;
            }
            let approval = merged.then_some(Approval::Guest(&mut stream));
            let result = remove_record_and_folder(git, *cleanup, &tree, step, Vec::new(), approval)
                .await
                .map_err(io::Error::other);
            if merged {
                stream.finish_write::<(), u64>(result).await
            } else {
                stream.reply(&result?).await
            }
        }
        Task::Measure(kept) => {
            check_kept(&root, &kept)?;
            stream
                .reply(&measure_kept_copy(&kept).await.map_err(io::Error::other)?)
                .await
        }
        Task::Delete(kept, common, id, deletion) => {
            check_kept(&root, &kept)?;
            if let Some(common) = &common {
                require_absolute(common)?;
            }
            let git = git.clone();
            records::hold_discard(id, async move {
                delete_kept_copy(&git, None, &kept, common.as_deref(), &id, deletion)
                    .await
                    .map_err(io::Error::other)
            })
            .await?;
            stream.reply(&()).await
        }
        Task::OpenStaged(folder) => {
            require_absolute(&folder)?;
            stream
                .reply(&StagedChangesWorktree::open_in_distribution(git, &root, &folder).await?)
                .await
        }
        Task::CloseStaged(holder, repository) => {
            require_absolute(&repository)?;
            StagedChangesWorktree::close_in_distribution(git, &root, holder, repository).await?;
            stream.reply(&()).await
        }
        Task::Leftovers => {
            stream
                .reply(&list_leftover_copies(&NAMES, &root).await?)
                .await
        }
        Task::RemoveLeftover(folder) => {
            remove_interrupted_copy(&NAMES, &root, &folder).await?;
            stream.reply(&()).await
        }
        Task::LockedPair(tree, old, common, reason) => {
            require_absolute(&tree)?;
            require_absolute(&old)?;
            require_absolute(&common)?;
            let _records = super::tree_records::hold_records(&common).await?;
            let owner = locked_pair(git, None, &tree, &old, &common, &reason).await?;
            stream.reply(&owner).await
        }
        Task::RebuildLink(transfer) => {
            require_absolute(&transfer.old)?;
            require_absolute(&transfer.tree)?;
            require_absolute(&transfer.common)?;
            let _records = super::tree_records::hold_records(&transfer.common).await?;
            let result = transfer.relink_here(Permit::Rebuilding).await?;
            stream.reply(&result).await
        }
        Task::Relink(transfer, prior) => {
            require_absolute(&transfer.old)?;
            require_absolute(&transfer.tree)?;
            require_absolute(&transfer.common)?;
            require_absolute(&transfer.owner.common)?;
            let _records = super::tree_records::hold_records(&transfer.common).await?;
            let updated = transfer
                .relink_here(Permit::Guest(&mut stream, prior))
                .await?;
            Permit::finished(&mut stream, updated).await
        }
        Task::Registration(tree, purpose) => {
            require_absolute(&tree)?;
            let registration = read_registration(git, None, &tree, purpose)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&registration).await
        }
        Task::Identify(tree, registered) => {
            check_tree(&root, &tree)?;
            let source = WorktreeSource::identify(git, None, &tree, registered)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&source).await
        }
        Task::Keep(tree, kept, id, copy, source) => {
            check_discard(&root, &tree, &kept, id)?;
            let git = git.clone();
            records::serve(stream, async move |desktop, copies| {
                records::hold_discard(id, async move {
                    let aside = WorktreeAside {
                        source: &source,
                        tree_folder: &tree,
                        kept_folder: &kept,
                        removed_worktree_id: &id,
                        copy: &copy,
                    };
                    let moved =
                        Box::pin(move_worktree_aside(tools(&git, &copies), aside, &desktop)).await;
                    match moved {
                        Ok(moved) => Ok(Kept::Moved(Box::new(moved))),
                        Err(MoveAsideError::Incomplete(error)) => {
                            Ok(Kept::Incomplete(error.to_string()))
                        }
                        Err(MoveAsideError::Failed(error))
                            if error.cleanup_failures().is_empty() =>
                        {
                            match (*error).into_parts() {
                                (KeepFailure::Move(FolderMoveError::Held(error)), _, _) => {
                                    Ok(Kept::Held(error.to_string()))
                                }
                                (failure, _, _) => Err(io::Error::other(failure)),
                            }
                        }
                        Err(error) => Err(io::Error::other(error)),
                    }
                })
                .await
            })
            .await
        }
        Task::UndoKeep(moved) => {
            check_discard(
                &root,
                &moved.tree_folder,
                &moved.kept_folder,
                moved.removed_worktree_id,
            )?;
            let git = git.clone();
            records::serve(stream, async move |desktop, copies| {
                records::hold_discard(moved.removed_worktree_id, async move {
                    Box::pin(moved.undo(tools(&git, &copies), &desktop))
                        .await
                        .map_err(io::Error::other)
                })
                .await
            })
            .await
        }
        Task::RecoverDiscard(tree, kept, id, record, registered) => {
            check_discard(&root, &tree, &kept, id)?;
            if let Some(path) = &record {
                require_absolute(path)?;
            }
            records::serve(stream, async move |desktop, _| {
                records::hold_discard(id, async move {
                    Box::pin(recover_discard(
                        &tree,
                        &kept,
                        id,
                        record.as_deref(),
                        registered.as_ref(),
                        &desktop,
                    ))
                    .await
                })
                .await
            })
            .await
        }
        Task::Restore(inputs) => {
            let (kept, mount) = *inputs;
            check_discard(
                &root,
                Path::new(kept.original_path.as_str()),
                Path::new(kept.kept_path.as_str()),
                kept.removed_worktree_id,
            )?;
            require_absolute(Path::new(mount.canonical_root.as_str()))?;
            let git = git.clone();
            records::serve(stream, async move |desktop, copies| {
                records::hold_discard(kept.removed_worktree_id, async move {
                    let claims = KeptCopyClaims::Windows(desktop.clone());
                    let tools = PutBackTools {
                        kept: tools(&git, &copies),
                        claims: &claims,
                    };
                    let placed = Box::pin(place_kept_tree(tools, &kept, &mount, &desktop))
                        .await
                        .map_err(io::Error::other)?;
                    match desktop
                        .record(
                            &placed.target_folder,
                            placed.new_branch.clone(),
                            placed.registration.clone(),
                        )
                        .await?
                    {
                        Ok(recorded) => Ok(recorded),
                        Err(failure) => {
                            let undo = Box::pin(placed.undo(tools, &desktop))
                                .await
                                .err()
                                .into_iter()
                                .collect();
                            Err(io::Error::other(CleanupFailures::new(
                                io::Error::other(failure),
                                undo,
                                "recording the put-back tree",
                            )))
                        }
                    }
                })
                .await
            })
            .await
        }
        Task::UndoRestore(mark, copy) => {
            check_kept(&root, &mark.kept_folder)?;
            check_tree(&root, &mark.target_folder)?;
            let WorktreeCopy::PuttingBack {
                removed_worktree_id,
                ..
            } = copy
            else {
                return Err(io::Error::other("missing put-back claim"));
            };
            let git = git.clone();
            records::serve(stream, async move |desktop, copies| {
                records::hold_discard(removed_worktree_id, async move {
                    let claims = KeptCopyClaims::Windows(desktop);
                    let tools = PutBackTools {
                        kept: tools(&git, &copies),
                        claims: &claims,
                    };
                    undo_put_back(tools, &mark, &copy, false)
                        .await
                        .map_err(io::Error::other)
                })
                .await
            })
            .await
        }
        Task::RemoveStale {
            id,
            kept,
            record,
            original,
            clear_names,
        } => {
            check_discard(&root, &original, &kept, id)?;
            require_absolute(&record)?;
            let git = git.clone();
            records::serve(stream, async move |desktop, _| {
                records::hold_discard(id, async move {
                    let claims = KeptCopyClaims::Windows(desktop);
                    let tools = StaleRecordTools {
                        claims: &claims,
                        names_in_use: &NAMES,
                    };
                    let common = common_folder_of_record(&record)
                        .ok_or_else(|| io::Error::other("missing common Git folder"))?;
                    let hold = hold_records(common).await?;
                    let target = KeptRecord {
                        id,
                        kept: &kept,
                        record: &record,
                        original: &original,
                    };
                    remove_stale_record_and_refs(tools, &git, None, target, &hold, clear_names)
                        .await
                        .map_err(io::Error::other)
                })
                .await
            })
            .await
        }
    }
}
