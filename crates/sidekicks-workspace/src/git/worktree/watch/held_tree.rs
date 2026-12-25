//! The daemon's own tree at a watched folder, held open for the folder's life, one handle a tree
//! and nothing polled, so once the tree's root goes the watch can read where it went: a tree moved
//! while the service runs has its move sent to the tree-move receivers, which follow it, and a
//! run's setup that finds the root gone first reads the same handle. A tree removed, put in the
//! trash or not readable is left to go on as a root that went, and its handle is closed by the
//! first read that finds it so, whichever copy read it: a folder deleted while a handle holds it
//! stays pending on some file systems, which would refuse its rebuild.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::file_watch::wsl::HeldDirectory;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_platforms::HeldFolderPlace;
use sidekicks_std::mutex_lock::lock;

use super::tree_state::read_standing_tree;
use super::{MovedTree, WatchTarget, WatcherShared};
use crate::folder::canonical_path::folder_key;
use crate::git::worktree::tree_records::ownership::{
    RegistrationRead, TreeRegistration, read_registration,
};
use crate::trust_envelope::same_location;

/// The daemon's standing tree at a watched folder, held open; a copy shares the one handle, which
/// a read that finds the tree gone closes for every copy.
#[derive(Clone)]
pub(super) struct HeldTree {
    // The open folder, `None` once a read found the tree gone; a read in flight keeps its own copy
    // until it ends.
    folder: Arc<Mutex<Option<Arc<HeldDirectory>>>>,
    git: crate::git::process::GitRunner,
    registration: TreeRegistration,
    worktree_id: WorktreeId,
    repo_mount_id: RepoMountId,
    // Its folder as its row stores it.
    root: PathBuf,
    // Where every git call on it runs.
    place: Option<Place>,
}

impl HeldTree {
    /// A second mount may be watching the same checkout. Only its original
    /// id, owner, registration and exact path can use the open handle.
    pub(super) fn belongs_to(
        &self,
        place: Option<&Place>,
        folder: &Path,
        mount: RepoMountId,
        id: WorktreeId,
        owner: &TreeRegistration,
    ) -> bool {
        self.worktree_id == id
            && self.repo_mount_id == mount
            && self.registration == *owner
            && self.place.as_ref() == place
            && same_location(place, &self.root, folder)
    }

    /// Keeps the original handle open through the move. A registration
    /// replaced after the watch started cannot inherit the handle.
    pub(super) fn proof(
        &self,
        moved: &MovedTree,
        owner: &TreeRegistration,
    ) -> Option<Arc<HeldDirectory>> {
        if !self.belongs_to(
            moved.place.as_ref(),
            &moved.old_root,
            moved.repo_mount_id,
            moved.worktree_id,
            owner,
        ) {
            return None;
        }
        lock(&self.folder).clone()
    }
}

/// Where a held tree stands, read once its root went.
pub(super) enum TreeLocation {
    /// At another folder: its move, to be followed.
    Elsewhere(MovedTree),
    /// Still at its folder.
    InPlace,
    /// Removed, put in the trash, not readable, or at a folder that cannot be resolved.
    Gone,
}

/// Where a held tree was found once its root went.
pub(super) enum TreeWhereabouts {
    /// Moved to another folder and sent to the tree-move receivers.
    Moved,
    /// Still at its folder.
    InPlace,
    /// Removed, put in the trash, not readable, or moved where it could not be followed.
    Gone,
}

/// Holds open the daemon's standing tree at `key`, the folder of `target`; `None` when no standing
/// tree is there. A row or a folder that cannot be read is logged, and the tree is not held.
pub(super) async fn hold_tree(
    shared: &WatcherShared,
    target: &WatchTarget,
    key: &Path,
) -> Option<HeldTree> {
    let tree = match read_standing_tree(shared, target).await {
        Ok(tree) => tree?.row,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the worktree at a working folder could not be read, so a move of it is not \
                 followed"
            );
            return None;
        }
    };
    let registration = tree.registration?;
    let path = key.to_path_buf();
    let opened = HeldDirectory::open(shared.deps.git.spawner(), target.place.as_ref(), path).await;
    match opened {
        Ok(folder) => {
            // Hold the directory first. A new occupant of this name cannot
            // inherit the ability to refresh an older checkout's Git pointer.
            match read_registration(
                &shared.deps.git,
                target.place.as_ref(),
                key,
                RegistrationRead::Check,
            )
            .await
            {
                Ok(Some(current)) if current == registration => {}
                Ok(_) => return None,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the held checkout could not be verified"
                    );
                    return None;
                }
            }
            Some(HeldTree {
                registration,
                git: shared.deps.git.clone(),
                folder: Arc::new(Mutex::new(Some(Arc::new(folder)))),
                worktree_id: tree.id,
                repo_mount_id: tree.repo_mount_id,
                root: PathBuf::from(tree.fs_root.as_str()),
                place: target.place.clone(),
            })
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a worktree's folder could not be held open, so a move of it is not followed"
            );
            None
        }
    }
}

/// Reads where `held`, the tree at `key`, went once its root went; a tree standing elsewhere has
/// its move sent. Every failure is logged and answers [`TreeWhereabouts::Gone`].
pub(super) async fn follow_tree(
    shared: &WatcherShared,
    key: &Path,
    held: &HeldTree,
) -> TreeWhereabouts {
    let moved = match locate_tree(key, held).await {
        TreeLocation::Elsewhere(moved) => moved,
        TreeLocation::InPlace => return TreeWhereabouts::InPlace,
        TreeLocation::Gone => return TreeWhereabouts::Gone,
    };
    // With no receiver nothing would follow it, so it goes on as a root that went.
    if shared.tree_moves.send(moved).is_err() {
        tracing::debug!("a worktree moved with no receiver to follow it");
        return TreeWhereabouts::Gone;
    }
    TreeWhereabouts::Moved
}

/// Reads where `held`, the tree at `key`, stands now through its open handle, closing the handle
/// for every copy once it reads [`TreeLocation::Gone`]. Every failure is logged and answers
/// `Gone`.
pub(super) async fn locate_tree(key: &Path, held: &HeldTree) -> TreeLocation {
    let location = read_location(key, held).await;
    if matches!(location, TreeLocation::Gone) {
        lock(&held.folder).take();
    }
    location
}

// Where `held` stands, read through its handle while one is open.
async fn read_location(key: &Path, held: &HeldTree) -> TreeLocation {
    let Some(folder) = lock(&held.folder).clone() else {
        return TreeLocation::Gone;
    };
    let place = folder.location().await;
    let new_root = match place {
        HeldFolderPlace::Standing(path) => path,
        HeldFolderPlace::Removed => return TreeLocation::Gone,
        HeldFolderPlace::Unreadable(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "where a worktree's folder went could not be read, so it is taken as gone"
            );
            return TreeLocation::Gone;
        }
    };
    match folder_key(&held.git, held.place.as_ref(), &new_root).await {
        Ok(new_key)
            if new_key == key && same_location(held.place.as_ref(), &held.root, &new_root) =>
        {
            return TreeLocation::InPlace;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a worktree's new folder could not be resolved, so the move is not followed"
            );
            return TreeLocation::Gone;
        }
    }
    TreeLocation::Elsewhere(MovedTree {
        worktree_id: held.worktree_id,
        repo_mount_id: held.repo_mount_id,
        old_root: held.root.clone(),
        new_root,
        place: held.place.clone(),
    })
}
