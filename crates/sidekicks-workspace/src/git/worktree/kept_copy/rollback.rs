//! Returning a checked-out tree to its old name. A partial original is
//! protected in a sibling directory. A complete kept tree can cross volumes
//! again. Both paths publish only after any changed registration is recorded.

use std::io;
use std::path::Path;

use sidekicks_platforms::{
    EntryIdentity, HeldFolder, LeftoverSweep, create_file_atomically, rename_without_replacing,
};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::folder_move::{FolderCopyError, FolderMoveError, FolderMoveTools, prepare_copy};
use super::identity::{CopyIdentity, folder_identity};
use super::original::{EntryStamp, changed, require_owner, require_pointer, verify_tree};
use super::{
    KEPT_TREE_ENTRY, KeptCopyTools, KeptCopyUndoError, KeptDeletion, MovedAsideWorktree,
    delete_kept_copy,
};
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::worktree::reads::read_pointer;
use crate::git::worktree::removed_store::rollback::ReturnRegistration;
use crate::git::worktree::tree_records::ownership::RegisteredWorktree;

/// Which complete copies stand after an unsuccessful retirement.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum UndoPlacement {
    /// The original directory returned in one rename.
    Returned,
    /// Both verified trees remain across volumes.
    Copied,
}

impl MovedAsideWorktree {
    /// Returns the tree and removes only an empty claim. A copied return
    /// preserves both verified trees. Failure leaves the row for repair.
    pub(crate) async fn undo(
        &self,
        tools: KeptCopyTools<'_>,
        returns: &impl ReturnRegistration,
    ) -> Result<UndoPlacement, KeptCopyUndoError> {
        let placement = undo_move(tools.folder_moves, self, returns)
            .await
            .map_err(KeptCopyUndoError::Move)?;
        if matches!(placement, UndoPlacement::Copied) {
            return Ok(placement);
        }
        delete_kept_copy(
            tools.git,
            tools.place,
            &self.kept_folder,
            Some(&self.registered.common),
            &self.removed_worktree_id,
            KeptDeletion::Pending(Some(self.identity.folder)),
        )
        .await?;
        Ok(placement)
    }
}

/// Returns a protected original after a failed removal. A final rmdir can leave
/// a residual folder without its pointer. Fails on changed ownership or a blocked slot.
pub(super) async fn return_original(
    identity: &CopyIdentity,
    original: &Path,
    tree: &Path,
    kept: &Path,
    record: &Path,
    owner: (&RegisteredWorktree, Option<HeldFolder>),
    returns: &impl ReturnRegistration,
) -> io::Result<()> {
    let (registered, held) = owner;
    let identity = *identity;
    let path = original.to_path_buf();
    let kept = kept.to_path_buf();
    let live = record.to_path_buf();
    let (kept, path, live) = joined(
        tokio::task::spawn_blocking(move || {
            identity.require(&kept, &path, &live)?;
            Ok((kept, path, live))
        })
        .await,
    )?;
    let pointer = path.join(GIT_ENTRY_NAME);
    let restore = if tokio::fs::symlink_metadata(&pointer)
        .await
        .none_if_missing()?
        .is_some()
    {
        require_owner(original, tree, record).await?;
        None
    } else {
        let kept_pointer = kept.join(KEPT_TREE_ENTRY).join(GIT_ENTRY_NAME);
        let contents = read_pointer(&kept_pointer).await?.ok_or_else(changed)?;
        require_pointer(&contents, tree, record).await?;
        Some(contents)
    };
    let renewing = restore.is_some();
    let prior = registered.registration.clone();
    let (kept, path, live, proof) = joined(
        tokio::task::spawn_blocking(move || {
            identity.require(&kept, &path, &live)?;
            if let Some(contents) = restore {
                prior.require_missing_pointer(&path, held.as_ref())?;
                create_file_atomically(&pointer, &contents, 0o600, LeftoverSweep::Unswept)
                    .map_err(io::Error::other)?;
            } else {
                prior.require_checkout(&path)?;
            }
            Ok((kept, path, live, EntryStamp::regular(&pointer)?))
        })
        .await,
    )?;
    registered.require_record(record).await?;
    require_owner(&path, tree, record).await?;
    let prior = &registered.registration;
    let next = if renewing {
        let next = prior.returned(&path, record, identity.original).await?;
        if !prior.same_moved_tree(&next) {
            return Err(changed());
        }
        if &next != prior {
            returns.renew(&next).await?;
        }
        next
    } else {
        prior.clone()
    };
    let destination = tree.to_path_buf();
    joined(
        tokio::task::spawn_blocking(move || {
            identity.require_captured_record(&kept, &live)?;
            next.require_checkout(&path)?;
            if EntryStamp::regular(&path.join(GIT_ENTRY_NAME))? != proof {
                return Err(changed());
            }
            restore_original(&path, &destination, identity.original)
        })
        .await,
    )
}

fn restore_original(original: &Path, tree: &Path, expected: EntryIdentity) -> io::Result<()> {
    if folder_identity(original)? != expected {
        return Err(changed());
    }
    rename_without_replacing(original, tree)?;
    if folder_identity(tree)? != expected {
        return Err(changed());
    }
    Ok(())
}

/// Restores the live name after a failed database write without displacing a new claim.
/// Across volumes, verifies the private copy before publishing it. On failure the whole
/// kept tree and pending row survive for repair.
async fn undo_move(
    tools: FolderMoveTools<'_>,
    moved: &MovedAsideWorktree,
    returns: &impl ReturnRegistration,
) -> Result<UndoPlacement, FolderMoveError> {
    let identity = moved.identity;
    let folder = &moved.kept_folder;
    let tree = &moved.tree_folder;
    let record = &moved.state.record_folder;
    let kept = folder.join(KEPT_TREE_ENTRY);
    moved
        .registered
        .require_record(record)
        .await
        .map_err(FolderMoveError::Rename)?;
    identity
        .check_move(folder, tree, record)
        .await
        .map_err(FolderMoveError::Rename)?;
    if identity.copy == identity.original {
        let from = kept.clone();
        let to = tree.clone();
        let owner = moved.registered.registration.clone();
        joined(
            tokio::task::spawn_blocking(move || {
                owner.require_checkout(&from)?;
                restore_original(&from, &to, identity.copy)
            })
            .await,
        )
        .map_err(FolderMoveError::Rename)?;
        require_owner(tree, tree, record)
            .await
            .map_err(FolderMoveError::Incomplete)?;
        return Ok(UndoPlacement::Returned);
    }
    let destination = folder.to_owned();
    let (staged, identity) = prepare_copy(
        tools,
        &kept,
        tree,
        moved.copy.clone(),
        identity.id,
        identity.copy,
        move |stage| identity.staging(&destination, stage),
    )
    .await?;
    let from = kept.clone();
    let to = staged.path.clone();
    let live = tree.clone();
    let root = folder.clone();
    let record_path = record.clone();
    let placed = joined(
        tokio::task::spawn_blocking(move || {
            let mut restored = identity;
            let selected = restored.stage.ok_or_else(changed)?;
            if super::identity::ChildFolderIdentity::read(&to)? != selected {
                return Err(changed());
            }
            restored.original = folder_identity(&to)?;
            verify_tree(&from, &to)?;
            identity.require_copy(&root, &from, &record_path)?;
            let proof = EntryStamp::regular(&to.join(GIT_ENTRY_NAME))?;
            Ok((restored, root, to, record_path, proof))
        })
        .await,
    );
    let (restored, root, to, record_path, proof) = match placed {
        Ok(restored) => restored,
        Err(error) => return Err(staged.discard(FolderCopyError::Verification(error)).await),
    };
    let publish = async {
        let next = moved
            .registered
            .registration
            .returned(&to, record, restored.original)
            .await?;
        require_owner(&to, tree, record).await?;
        returns.renew(&next).await?;
        identity.check_move(folder, tree, record).await?;
        joined(
            tokio::task::spawn_blocking(move || {
                identity.require_captured_record(&root, &record_path)?;
                next.require_checkout(&to)?;
                if EntryStamp::regular(&to.join(GIT_ENTRY_NAME))? != proof {
                    return Err(changed());
                }
                restored.update(&root, &identity)?;
                restore_original(&to, &live, restored.original)?;
                restored.published(&root, &live)
            })
            .await,
        )
    };
    let restored = publish.await.map_err(FolderMoveError::Incomplete)?;
    require_owner(tree, tree, record)
        .await
        .map_err(FolderMoveError::Incomplete)?;
    let tree = tree.clone();
    let root = folder.clone();
    let record = record.clone();
    joined(
        tokio::task::spawn_blocking(move || {
            restored.require(&root, &tree, &record)?;
            verify_tree(&kept, &tree)?;
            restored.require(&root, &tree, &record)
        })
        .await,
    )
    .map_err(FolderMoveError::Incomplete)?;
    restored
        .finish_retirement(folder)
        .await
        .map_err(FolderMoveError::Incomplete)?;
    Ok(UndoPlacement::Copied)
}
