//! Restore the kept checkout before removing this attempt's records and branch.
//! Retain the mark when the placement cannot be proved or cleanup fails.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::worktree::copy_progress::WorktreeCopy;
use sidekicks_platforms::{HeldFolder, entry_identity, rename_without_replacing};
use sidekicks_std::missing_entry::MissingEntry;

use super::placement::Placement;
use super::record::{BranchStore, Repository, verify_branch};
use super::unmarked_names::{Reservation, changed, recover_placement};
use super::{PutBackBranch, PutBackMark, PutBackTools};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::claims::KeptCopyClaimsReadError;
use crate::git::worktree::kept_copy::identity::{CopyIdentity, folder_identity};
use crate::git::worktree::kept_copy::original::{
    pending_original, remove_copied_children, verify_copied_checkout,
};
use crate::git::worktree::kept_copy::saved_state::settings::in_repository;
use crate::git::worktree::kept_copy::saved_state::{RefStore, RefStorePayload, SavedStateError};
use crate::git::worktree::kept_copy::{KEPT_TREE_ENTRY, RowWriteError};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LINKED_RECORDS_FOLDER_NAME, UpstreamDistanceRead, common_folder_of_record,
    read_ref_heads,
};
use crate::git::worktree::stale_record::{StaleRecordError, is_same_git_file, read_named_git_file};
use crate::git::worktree::tree_records::hold_records;

/// One step of undoing a put-back that failed; the mark stays for the next try.
#[derive(Debug, thiserror::Error)]
pub(crate) enum PutBackUndoError {
    /// A file or folder could not be read or removed.
    #[error("{} could not be read or removed", path.display())]
    File {
        /// The entry.
        path: PathBuf,
        /// The failure.
        #[source]
        source: io::Error,
    },
    /// The stored record folder is no worktree record, so nothing is removed there.
    #[error(
        "the put-back's stored record folder {} is not a worktree record",
        record_folder.display()
    )]
    NotARecord {
        /// The stored record folder.
        record_folder: PathBuf,
    },
    /// The record or the tree's `.git` could not be read to compare it.
    #[error(transparent)]
    Record(StaleRecordError),
    /// Where the repository keeps its refs could not be read.
    #[error(transparent)]
    StoreSettings(SavedStateError),
    /// What live trees and put-backs claim could not be read.
    #[error(transparent)]
    Claims(KeptCopyClaimsReadError),
    /// git could not read or delete the put-back's branch.
    #[error("git could not read or delete the put-back's branch")]
    Branch(#[source] GitError),
    /// The mark could not be cleared once everything was undone.
    #[error("the put-back's mark could not be cleared")]
    ClearMark(#[source] RowWriteError),
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> PutBackUndoError {
    let path = path.to_path_buf();
    move |source| PutBackUndoError::File { path, source }
}

// Keep the branch's actual store selected across removal of the record.
// The absent record is never evidence that a repository owns this attempt.
struct HeldStore {
    repository: Repository,
    external: Option<(RefStorePayload, HeldFolder)>,
}

impl HeldStore {
    async fn recover(
        tools: PutBackTools<'_>,
        common: &Path,
        expected: &BranchStore,
    ) -> Result<Self, PutBackUndoError> {
        let repository = Repository::open(common, Some(expected))
            .await
            .map_err(at(common))?;
        let settings = RefStore::read(tools.git(), tools.place(), common)
            .await
            .map_err(PutBackUndoError::StoreSettings)?;
        if settings.reftable != expected.reftable {
            return Err(at(common)(changed()));
        }
        let expected_external = expected.external;
        joined(
            tokio::task::spawn_blocking(move || {
                let external = match (settings.payload, expected_external) {
                    (None, None) => None,
                    (Some(payload), Some(identity)) if !identity.is_ambiguous() => {
                        let folder = &payload.folder;
                        let held = HeldFolder::open_stored(folder, folder)?;
                        held.require_identity(folder, identity)?;
                        Some((payload, held))
                    }
                    _ => return Err(changed()),
                };
                let held = Self {
                    repository,
                    external,
                };
                held.require()?;
                Ok(held)
            })
            .await,
        )
        .map_err(at(common))
    }

    fn require(&self) -> io::Result<()> {
        if let Some((payload, held)) = &self.external {
            held.require_named_entry(&payload.folder)?;
        }
        self.repository.require(None)
    }
}

/// Recover a marked attempt on its owning disk. The record and branch
/// must stay in place until the checkout is safely back in its kept folder.
/// A failure leaves the mark for the next attempt.
pub(crate) async fn undo_put_back(
    tools: PutBackTools<'_>,
    mark: &PutBackMark,
    progress: &WorktreeCopy,
    unrecorded_branch: bool,
) -> Result<(), PutBackUndoError> {
    let record = &mark.record_folder;
    let common = common_folder_of_record(record)
        .filter(|_| {
            record.is_absolute()
                && record.parent().and_then(Path::file_name)
                    == Some(OsStr::new(LINKED_RECORDS_FOLDER_NAME))
        })
        .ok_or_else(|| PutBackUndoError::NotARecord {
            record_folder: record.clone(),
        })?;
    let hold = hold_records(common).await.map_err(at(record))?;
    let kept = &mark.kept_folder;
    let Some((copy, placement)) = recover_placement(tools.stale_record(), mark, progress, &hold)
        .await
        .map_err(at(kept))?
    else {
        return Ok(());
    };
    let branch = mark
        .new_branch
        .as_ref()
        .filter(|_| placement.made_branch || unrecorded_branch);
    let store = if branch.is_some() || placement.refs.is_some() {
        Some(Arc::new(
            HeldStore::recover(tools, common, &placement.branch_store).await?,
        ))
    } else {
        None
    };
    let copy = undo_placement(mark, &copy, &placement, store.clone()).await?;
    if let Some(branch) = branch {
        delete_own_branch(
            tools,
            record,
            branch,
            store.ok_or_else(|| at(record)(changed()))?,
        )
        .await?;
    }
    Reservation {
        kept: kept.clone(),
        copy,
    }
    .finish(None)
    .await
    .map_err(at(kept))
}

// A later use of either record name blocks cleanup. Keep the selected
// repository and external store held until every removal has settled.
async fn undo_placement(
    mark: &PutBackMark,
    copy: &CopyIdentity,
    placement: &Placement,
    store: Option<Arc<HeldStore>>,
) -> Result<CopyIdentity, PutBackUndoError> {
    let record = &mark.record_folder;
    let named = read_named_git_file(record)
        .await
        .map_err(PutBackUndoError::Record)?;
    let target = mark.target_folder.join(GIT_ENTRY_NAME);
    if named.is_some()
        && !is_same_git_file(named.as_deref(), Some(&target))
            .await
            .map_err(PutBackUndoError::Record)?
    {
        return Err(at(record)(changed()));
    }
    let refs = if let Some(identity) = placement.refs {
        let (payload, _) = store
            .as_ref()
            .and_then(|owner| owner.external.as_ref())
            .ok_or_else(|| at(record)(changed()))?;
        let name = record
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| at(record)(changed()))?;
        Some((payload.tree_refs_folder(name), identity))
    } else {
        None
    };
    let saved = mark.clone();
    let (copy, placement) = (*copy, *placement);
    joined(
        tokio::task::spawn_blocking(move || {
            let require_store = || store.as_ref().map_or(Ok(()), |owner| owner.require());
            require_store()?;
            let record = &saved.record_folder;
            let target = &saved.target_folder;
            let kept = &saved.kept_folder;
            let tree = kept.join(KEPT_TREE_ENTRY);
            let copy = copy.resolve_stage(kept, target)?;
            let names = copy.names.as_ref().ok_or_else(changed)?;
            let has_kept = entry_identity(&tree).none_if_missing()?.is_some();
            if has_kept {
                copy.require_captured_tree(kept)?;
                names.remove_empty_target(target)?;
            }
            let live = entry_identity(target).none_if_missing()?.is_some();
            let retiring = pending_original(target, copy.id);
            let copied = placement.tree.identity != copy.copy;
            let pending = copied && entry_identity(&retiring).none_if_missing()?.is_some();
            if live && pending || !has_kept && (!live || copied) {
                return Err(changed());
            }
            // Missing names are acceptable after an interrupted deletion,
            // never as authority to remove an extant checkout.
            let inspect = || {
                require_store()?;
                let selected = if entry_identity(record).none_if_missing()?.is_some() {
                    Some(placement.check_record(kept, record, names)?)
                } else {
                    None
                };
                let payload = if let Some((path, identity)) = &refs {
                    if folder_identity(path.parent().ok_or_else(changed)?)? != identity.parent {
                        return Err(changed());
                    }
                    if entry_identity(path).none_if_missing()?.is_some() {
                        Some((path, placement.check_refs(kept, path)?))
                    } else {
                        None
                    }
                } else {
                    None
                };
                Ok((selected, payload))
            };
            let authorize = || {
                let (selected, payload) = inspect()?;
                if !placement.can_return_tree()
                    || selected.is_none()
                    || (refs.is_some() && payload.is_none())
                {
                    return Err(changed());
                }
                Ok(())
            };
            let mut copy = copy;
            if live || pending {
                if copied {
                    undo_copied_tree(&saved, &copy, &placement, &retiring, pending, authorize)?;
                } else {
                    if has_kept {
                        return Err(changed());
                    }
                    let selected = HeldFolder::open_stored(target, target)?;
                    selected.require_identity(target, placement.tree)?;
                    let pointer = placement.pointer(target)?;
                    copy.require_tree(kept, target)?;
                    authorize()?;
                    // The stamp must be durable before the exclusive return.
                    // A restart on either side can verify the publication.
                    if pointer != copy.pointer {
                        let previous = copy;
                        copy.pointer = pointer;
                        copy.update(kept, &previous)?;
                    }
                    if placement.pointer(target)? != pointer {
                        return Err(changed());
                    }
                    selected.require_identity(target, placement.tree)?;
                    rename_without_replacing(target, &tree)?;
                    selected.require_identity(&tree, placement.tree)?;
                }
            }
            copy.require_captured_tree(kept)?;
            let (record_files, payload) = inspect()?;
            let check = |copy: &CopyIdentity| {
                require_store()?;
                copy.require_captured_tree(kept)?;
                if entry_identity(target).none_if_missing()?.is_some() {
                    return Err(changed());
                }
                Ok(())
            };
            if let Some((path, files)) = payload {
                check(&copy)?;
                files.remove(path, kept, &mut copy, true)?;
            }
            check(&copy)?;
            if let Some(files) = record_files {
                files.remove(record, kept, &mut copy, false)?;
            }
            Ok(copy)
        })
        .await,
    )
    .map_err(at(record))
}

// Move the checked copy off the public name. It never enters the
// unpublished-stage sweep. Only verified children may be removed.
fn undo_copied_tree(
    mark: &PutBackMark,
    copy: &CopyIdentity,
    placement: &Placement,
    retiring: &Path,
    pending: bool,
    authorize: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let live = if pending {
        retiring
    } else {
        &mark.target_folder
    };
    let selected = HeldFolder::open_stored(live, live)?;
    selected.require_identity(live, placement.tree)?;
    let name = Path::new(GIT_ENTRY_NAME);
    if pending
        && !placement.tree.is_ambiguous()
        && entry_identity(&live.join(name))
            .none_if_missing()?
            .is_none()
    {
        authorize()?;
        return selected.remove_empty(live);
    }
    let pointer = placement.pointer(live)?;
    let tree = mark.kept_folder.join(KEPT_TREE_ENTRY);
    let entries = verify_copied_checkout(live, &tree, pending)?;
    copy.require_captured_tree(&mark.kept_folder)?;
    authorize()?;
    if placement.pointer(live)? != pointer {
        return Err(changed());
    }
    selected.require_identity(live, placement.tree)?;
    if !pending {
        rename_without_replacing(live, retiring)?;
    }
    selected.require_identity(retiring, placement.tree)?;
    if placement.pointer(retiring)? != pointer {
        return Err(changed());
    }
    remove_copied_children(retiring, &tree, entries)?;
    copy.require_captured_tree(&mark.kept_folder)?;
    let (file, facts) = selected
        .open_isolated_file(retiring, name)?
        .ok_or_else(changed)?;
    if facts.identity != pointer.identity
        || !selected.remove_regular_file_while(retiring, name, &file, || {
            Ok(placement.pointer(retiring)? == pointer)
        })?
    {
        return Err(changed());
    }
    selected.remove_empty(retiring)
}

// Runs once the put-back's record is gone, so a tree git still lists on the branch is another's.
// By its ref, at the commit it was made at: a branch moved since is someone's work, and one a live
// tree's row or another put-back's mark names in this repository is that tree's.
async fn delete_own_branch(
    tools: PutBackTools<'_>,
    record_folder: &Path,
    branch: &PutBackBranch,
    store: Arc<HeldStore>,
) -> Result<(), PutBackUndoError> {
    let common_folder = &store.repository.common;
    if is_branch_claimed(tools, branch, common_folder, record_folder).await? {
        return Ok(());
    }
    let branch_ref = format!("{BRANCH_REF_PREFIX}{}", branch.name);
    let heads = read_ref_heads(
        tools.git(),
        tools.place(),
        common_folder,
        &[branch_ref.as_str()],
        UpstreamDistanceRead::Skipped,
    )
    .await
    .map_err(PutBackUndoError::Branch)?;
    let is_unmoved_and_unheld = heads
        .get(&branch_ref)
        .is_some_and(|head| head.commit == branch.commit.as_str() && head.checked_out_at.is_none());
    // Read again just before the delete, so a put-back that marked the branch since keeps it.
    if !is_unmoved_and_unheld
        || is_branch_claimed(tools, branch, common_folder, record_folder).await?
    {
        return Ok(());
    }
    verify_branch(tools, common_folder, branch)
        .await
        .map_err(PutBackUndoError::Branch)?;
    let selected = Arc::clone(&store);
    joined(tokio::task::spawn_blocking(move || selected.require()).await)
        .map_err(at(common_folder))?;
    // Do not follow a symbolic replacement arriving after the final read.
    tools
        .git()
        .run(
            tools.place(),
            GitCall::write(in_repository(
                common_folder,
                &[
                    "update-ref",
                    "--no-deref",
                    "-d",
                    branch_ref.as_str(),
                    branch.commit.as_str(),
                ],
            )),
        )
        .await
        .map_err(PutBackUndoError::Branch)?;
    Ok(())
}

// Whether a live tree's row or another put-back's mark claims `branch` in the repository whose git
// common folder is `common_folder`.
async fn is_branch_claimed(
    tools: PutBackTools<'_>,
    branch: &PutBackBranch,
    common_folder: &Path,
    record_folder: &Path,
) -> Result<bool, PutBackUndoError> {
    tools
        .claims
        .is_branch_claimed(&branch.name, common_folder, record_folder)
        .await
        .map_err(PutBackUndoError::Claims)
}
