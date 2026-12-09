//! Where a tree the daemon made finds its branch: gone, free, checked out in that same tree, or
//! held anywhere else. A tree is told from any other by git's id for it, the name of the folder
//! that holds its record inside the repository's `worktrees/`, which a `git worktree move` and a
//! repair keep; never by its branch alone, which a tree the person made can hold too. A tree the
//! person made is never taken for the daemon's while git keeps the daemon tree's record. Once that
//! record is pruned, git gives its name to the next tree added at a folder of the same name, so a
//! tree the person adds at such a folder on the session's branch is taken as the session's own.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;

use crate::folder::canonical_path::canonical_folder_path;
use crate::git::process::{GitError, GitRunner};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LinkedTreeRecordError, UpstreamDistanceRead, read_ref_heads,
};
use crate::git::worktree::tree_records::read_tree_git_id;

/// The daemon's tree as its row records it, whose branch is read.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DaemonTree<'a> {
    /// The branch it is on.
    pub(crate) branch: &'a str,
    /// Its folder as its row stores it.
    pub(crate) folder: &'a Path,
    /// git's id for it, `None` on a row no id was stamped on, which no tree matches.
    pub(crate) git_worktree_id: Option<&'a str>,
}

/// Where a daemon tree's branch stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BranchStanding {
    /// The branch is no longer in the repository.
    Gone,
    /// No tree holds the branch but git's stale record of the tree's own folder, which is gone, so
    /// the tree can be made again there on it.
    Free,
    /// The tree itself holds it at this folder, which stands: the tree's own folder, or the one it
    /// moved to.
    InTree(PathBuf),
    /// Another tree holds it at this folder, the repository's own checkout among them, or a stale
    /// record of a folder that is gone, so the tree can be neither followed nor made again.
    Elsewhere(PathBuf),
}

/// Why where a branch stands could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BranchStandingError {
    /// A git read failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The tree's folder or the folder holding the branch could not be resolved to compare them.
    #[error("a worktree's folder could not be resolved")]
    Folder(#[source] io::Error),
}

/// Reads where `tree`'s branch stands in the repository at `repository`, run for the project at
/// `place`. Fails as git's reads fail, a folder git cannot enter aside, and with `Folder` when the
/// folder git names and the tree's own cannot be resolved to compare them.
pub(crate) async fn read_branch_standing(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    tree: DaemonTree<'_>,
) -> Result<BranchStanding, BranchStandingError> {
    let ref_name = format!("{BRANCH_REF_PREFIX}{}", tree.branch);
    let Some(head) = read_ref_heads(
        git,
        place,
        repository,
        &[ref_name.as_str()],
        UpstreamDistanceRead::Skipped,
    )
    .await?
    .remove(&ref_name) else {
        return Ok(BranchStanding::Gone);
    };
    let Some(holder) = head.checked_out_at else {
        return Ok(BranchStanding::Free);
    };
    let id = read_tree_git_id(git, place, &holder)
        .await
        .map_err(|failure| match failure {
            LinkedTreeRecordError::Git(failure) => BranchStandingError::Git(failure),
            LinkedTreeRecordError::Resolve(failure) => BranchStandingError::Folder(failure),
        })?;
    if id.is_some() && id.as_deref() == tree.git_worktree_id {
        return Ok(BranchStanding::InTree(holder));
    }
    // No record read from the folder: the repository's own checkout, or a folder git cannot enter
    // since it is gone, whose record holding the branch is stale.
    if id.is_none() {
        let own = canonical_folder_path(tree.folder)
            .await
            .map_err(BranchStandingError::Folder)?;
        let held = canonical_folder_path(&holder)
            .await
            .map_err(BranchStandingError::Folder)?;
        if own == held {
            return Ok(BranchStanding::Free);
        }
    }
    Ok(BranchStanding::Elsewhere(holder))
}
