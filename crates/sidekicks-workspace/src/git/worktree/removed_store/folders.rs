//! The folder shape used when moving a tree aside and before deleting the copy.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::worktree::lifecycle::RemovedWorktreeId;

use crate::git::worktree::naming::REMOVED_WORKTREES_FOLDER_NAME;
use crate::git::worktree::rows::WorktreeRow;
use crate::wsl::join;

/// Where a tree's kept copy goes: `<project folder>/.removed/<name>-<removed id>/`.
pub(crate) fn kept_folder_for(
    worktree: &WorktreeRow,
    place: Option<&Place>,
    removed_worktree_id: &RemovedWorktreeId,
) -> PathBuf {
    kept_folder_for_tree(
        Path::new(worktree.fs_root.as_str()),
        place,
        removed_worktree_id,
    )
}

/// The unique kept folder for this tree path and discard, on the machine holding the tree.
/// The caller must first establish that the path names a worktree under a project.
pub(crate) fn kept_folder_for_tree(
    fs_root: &Path,
    place: Option<&Place>,
    removed_worktree_id: &RemovedWorktreeId,
) -> PathBuf {
    let project_folder = fs_root
        .parent()
        .expect("a tree's folder sits inside its project's folder");
    let name = fs_root
        .file_name()
        .expect("a tree's folder ends in its name");
    let removed = join(place, project_folder, REMOVED_WORKTREES_FOLDER_NAME);
    join(
        place,
        &removed,
        &format!("{}-{removed_worktree_id}", name.to_string_lossy()),
    )
}

/// Only the per-project removed folder can be the target of a recursive kept-copy deletion.
pub(crate) fn is_kept_folder(root: &Path, kept_folder: &Path) -> bool {
    kept_folder.strip_prefix(root).is_ok_and(|relative| {
        let parts = relative.components().collect::<Vec<_>>();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| matches!(part, Component::Normal(_)))
            && parts[1] == Component::Normal(OsStr::new(REMOVED_WORKTREES_FOLDER_NAME))
    })
}
