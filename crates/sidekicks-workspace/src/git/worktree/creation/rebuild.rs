//! The rebuild of a tree the daemon made whose folder was deleted outside the app, at the same
//! folder on its own branch. git's stale record of exactly that folder is removed, never pruned
//! with the rest, then the tree is made again under a record of its own: git names a tree's record
//! after the folder it is added at, and a copy of the old tree moved away still points at the old
//! record's name, so a tree added at the same folder would share its HEAD and index with that copy.
//! The tree is added beside the folder with nothing checked out and its HEAD on a branch no ref
//! holds, moved into the folder, and only there checked out on its branch, so the checkout and its
//! hook run in the tree's own folder and the hook is told the tree is new, as a plain add tells it.
//!
//! git's record of the folder is never forced, so a record git keeps locked and a branch checked
//! out in another tree refuse in git's own words, and the branch itself is never changed; only a
//! tree this rebuild's own spelling marks is forced away. A step that fails leaves no folder or
//! record of its own, unless git checked the tree out before its checkout hook failed, which is
//! kept as a creation keeps it. A rebuild cut short between its add and its move left a tree beside
//! the folder, and one cut short between its move and its checkout left a tree at the folder on a
//! branch of its own spelling; the next rebuild of that folder removes either whole.

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_std::cleanup_failures::CleanupFailures;

use super::free_name::is_tree_made;
use super::undo::remove_unrecorded_tree;
use crate::folder::canonical_path::folder_key;
use crate::git::branch_name_pattern::last_fatal_line;
use crate::git::process::{GitCall, GitError, GitRunner, in_folder, read_git_common_folder};
use crate::git::worktree::folder_names::read_folder_names;
use crate::git::worktree::leftover_name::{
    LeftoverKind, is_leftover_name, is_random_suffix, leftover_name, random_suffix,
};
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, LinkedTreeRecordError, ListedWorktree, UpstreamDistanceRead,
    read_listed_worktrees, read_ref_heads,
};
use crate::git::worktree::tree_records::hold_records;

// What a failed rebuild's cleanups name, as a log line says it.
const REBUILD_OPERATION: &str = "rebuilding a deleted worktree";

// The branch the tree's HEAD names until its checkout, which no ref ever holds, before its random
// suffix.
const UNBORN_BRANCH_PREFIX: &str = "sidekicks-rebuilding-";

/// Why a deleted tree could not be rebuilt; a git refusal reads as git's own `fatal:` line.
#[derive(Debug, thiserror::Error)]
pub enum TreeRebuildError {
    /// The branch the tree was on is no longer in the repository.
    #[error("the branch {0} is gone, so the worktree cannot be rebuilt from it")]
    BranchGone(String),
    /// A git call failed.
    #[error("{}", git_words(.0))]
    Git(#[from] GitError),
    /// git's records of the repository's trees could not be held, or a folder could not be
    /// resolved to compare it with one.
    #[error("git's records of the repository's worktrees could not be read")]
    Records(#[source] io::Error),
    /// The system gave no random bytes for the names the tree is made under.
    #[error("the rebuilt worktree could not be named")]
    Name(#[source] getrandom::Error),
    /// A folder appeared at the tree's folder while the tree was made, so the tree did not move in.
    #[error("a folder appeared at {} while the worktree was rebuilt", .0.display())]
    FolderTaken(PathBuf),
    /// Whether the tree moved into its folder could not be read.
    #[error("the rebuilt worktree's folder could not be read")]
    Folder(#[source] io::Error),
    /// The failure, beside the failures of removing the half-made tree.
    #[error(transparent)]
    Undone(Box<CleanupFailures<TreeRebuildError, Box<dyn Error + Send + Sync>>>),
}

/// Makes the tree at `folder` again on `branch` in the repository at `repository`, run for the
/// project at `place`, once nothing stands at `folder` but what a rebuild cut short left there, and
/// answers the commit the branch names, which the tree's HEAD now is. Removes git's record of
/// `folder` first where git still lists one, with that leftover's whole tree.
/// Fails with `BranchGone` before any write when the branch is gone, with git's words when git
/// refuses, and with `FolderTaken` when a folder appeared at `folder` meanwhile; a tree a failed
/// step left is removed again, its removal's failures carried beside it.
pub(crate) async fn rebuild_tree(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
    branch: &str,
) -> Result<String, TreeRebuildError> {
    if let Some(Place::Wsl(distribution)) = place {
        let common = read_git_common_folder(git, place, repository, None).await?;
        let _held = crate::git::worktree::tree_records::hold_records_in(git, place, &common)
            .await
            .map_err(TreeRebuildError::Records)?;
        let task = super::disk::Task::Rebuild(repository.into(), folder.into(), branch.to_owned());
        return super::disk::request(git, distribution, task)
            .await
            .map_err(TreeRebuildError::Records);
    }
    // Read first, so a branch that is gone refuses before anything is written; the checkout's
    // `--no-guess` keeps git from cutting a new branch from a remote's of the same name.
    let ref_name = format!("{BRANCH_REF_PREFIX}{branch}");
    let head = read_ref_heads(
        git,
        place,
        repository,
        &[ref_name.as_str()],
        UpstreamDistanceRead::Skipped,
    )
    .await?
    .remove(&ref_name)
    .ok_or_else(|| TreeRebuildError::BranchGone(branch.to_owned()))?
    .commit;
    let common_folder = read_git_common_folder(git, place, repository, None).await?;
    let records_hold = hold_records(&common_folder)
        .await
        .map_err(TreeRebuildError::Records)?;
    remove_leftover_rebuilds(git, place, repository, folder).await;
    // git refuses to move a tree to a folder it still lists as a missing tree; only that one record
    // goes, named by the path git records, which git matches as written even where its parents are
    // gone. A rebuild cut short after its move left its tree at the folder, which goes whole, with
    // whatever a checkout cut short wrote there.
    if let Some(listed) = find_listed_tree(git, place, repository, folder)
        .await
        .map_err(TreeRebuildError::from)?
    {
        let mut arguments = if is_rebuild_leftover(&listed) {
            in_folder(repository, &["worktree", "remove", "--force", "--force"])
        } else {
            in_folder(repository, &["worktree", "remove"])
        };
        arguments.push(OsString::from(listed.path.as_os_str()));
        git.run(place, GitCall::write(arguments)).await?;
    }
    let made = make_tree(git, place, repository, folder, branch, &head).await;
    drop(records_hold);
    made.map(|()| head)
}

// Adds the tree beside `folder` at `head` with nothing checked out and its HEAD on a branch no ref
// holds, moves it into `folder`, and checks `branch` out there; a step that fails removes the tree
// from where it then stands.
async fn make_tree(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
    branch: &str,
    head: &str,
) -> Result<(), TreeRebuildError> {
    let beside = leftover_name(folder, LeftoverKind::Rebuilding).map_err(TreeRebuildError::Name)?;
    let unborn_branch = format!(
        "{BRANCH_REF_PREFIX}{UNBORN_BRANCH_PREFIX}{}",
        random_suffix().map_err(TreeRebuildError::Name)?
    );
    let mut add = in_folder(
        repository,
        &["worktree", "add", "--detach", "--no-checkout"],
    );
    add.extend([OsString::from(beside.as_os_str()), OsString::from(head)]);
    // HEAD on a branch no ref holds, so the checkout's hook is told the tree is new, by the zeros
    // a plain add passes it, and no ref is ever held by that name.
    let unborn_head = in_folder(&beside, &["symbolic-ref", "HEAD", unborn_branch.as_str()]);
    let mut move_in = in_folder(repository, &["worktree", "move"]);
    move_in.extend([
        OsString::from(beside.as_os_str()),
        OsString::from(folder.as_os_str()),
    ]);
    for arguments in [add, unborn_head, move_in] {
        if let Err(failure) = git.run(place, GitCall::write(arguments)).await {
            return Err(undo(
                git,
                place,
                repository,
                &[beside.as_path()],
                failure.into(),
                None,
            )
            .await);
        }
    }
    // git moves a tree into a folder that stands at its destination, so a folder that appeared
    // there since the read now holds the tree under its name beside the folder.
    let nested = folder.join(beside.file_name().expect("a leftover name ends in a name"));
    match tokio::fs::try_exists(&nested).await {
        Ok(false) => {}
        Ok(true) => {
            let taken = TreeRebuildError::FolderTaken(folder.to_owned());
            return Err(undo(git, place, repository, &[nested.as_path()], taken, None).await);
        }
        Err(read) => {
            let unread = TreeRebuildError::Folder(read);
            return Err(undo(
                git,
                place,
                repository,
                &[nested.as_path(), folder],
                unread,
                None,
            )
            .await);
        }
    }
    let mut check_out = in_folder(
        folder,
        &["checkout", "--no-recurse-submodules", "--no-guess"],
    );
    check_out.extend([OsString::from(branch), OsString::from("--")]);
    let Err(failure) = git.run(place, GitCall::write(check_out)).await else {
        return Ok(());
    };
    // git runs the checkout hook only once HEAD is on the branch, and a failing hook does not undo
    // the checkout.
    let judgment_failure = match is_tree_made(git, place, folder).await {
        Ok(true) => {
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                "a rebuilt worktree's checkout hook failed; the tree is kept"
            );
            return Ok(());
        }
        Ok(false) => None,
        Err(judgment_failure) => Some(judgment_failure),
    };
    Err(undo(
        git,
        place,
        repository,
        &[folder],
        failure.into(),
        judgment_failure,
    )
    .await)
}

// `failure`, beside the failures of removing the tree this rebuild made from each folder of `trees`
// and of `judgment_failure`, the read of whether the tree was made.
async fn undo(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    trees: &[&Path],
    failure: TreeRebuildError,
    judgment_failure: Option<Box<dyn Error + Send + Sync>>,
) -> TreeRebuildError {
    let mut undo_failures = Vec::new();
    for tree in trees {
        undo_failures.extend(remove_unrecorded_tree(git, place, repository, tree).await);
    }
    undo_failures.extend(judgment_failure);
    if undo_failures.is_empty() {
        return failure;
    }
    TreeRebuildError::Undone(Box::new(CleanupFailures::new(
        failure,
        undo_failures,
        REBUILD_OPERATION,
    )))
}

// Removes the trees an earlier rebuild of `folder` left beside it when it was cut short between
// its add and its move. Each holds no branch and no work, so a failure is logged and the rebuild
// goes on.
async fn remove_leftover_rebuilds(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
) {
    let (Some(parent), Some(base)) = (folder.parent(), folder.file_name().and_then(OsStr::to_str))
    else {
        return;
    };
    let names = match read_folder_names(parent).await {
        Ok(names) => names,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the folder a rebuilt worktree sits in could not be read for an earlier \
                 rebuild's leftovers"
            );
            return;
        }
    };
    for name in names {
        if !is_leftover_name(&name, Some(base), LeftoverKind::Rebuilding) {
            continue;
        }
        for failure in remove_unrecorded_tree(git, place, repository, &parent.join(name)).await {
            tracing::warn!(
                error = &*failure as &(dyn Error + 'static),
                "an earlier rebuild's leftover worktree could not be removed"
            );
        }
    }
}

/// Whether `listed` is a tree a rebuild cut short left half made, never a place to work: one beside
/// a folder under the rebuild's leftover name, or one moved into its folder whose HEAD names, and
/// does not resolve, a branch of the rebuild's own spelling, which no ref holds.
pub(crate) fn is_rebuild_leftover(listed: &ListedWorktree) -> bool {
    let is_beside = listed
        .path
        .file_name()
        .is_some_and(|name| is_leftover_name(name, None, LeftoverKind::Rebuilding));
    let is_moved_in = listed.head_commit.is_none()
        && listed
            .branch_name
            .as_deref()
            .and_then(|branch| branch.strip_prefix(UNBORN_BRANCH_PREFIX))
            .is_some_and(is_random_suffix);
    is_beside || is_moved_in
}

/// git's record of the linked tree it lists at `folder` in the repository at `repository`, both
/// paths compared resolved; `None` when it lists none there. Fails as the listing fails, and with
/// `Resolve` when a folder cannot be resolved.
pub(crate) async fn find_listed_tree(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
) -> Result<Option<ListedWorktree>, LinkedTreeRecordError> {
    let target = folder_key(git, place, folder)
        .await
        .map_err(LinkedTreeRecordError::Resolve)?;
    for listed in read_listed_worktrees(git, place, repository, None).await? {
        if listed.is_main_checkout || listed.is_bare {
            continue;
        }
        if folder_key(git, place, &listed.path)
            .await
            .map_err(LinkedTreeRecordError::Resolve)?
            == target
        {
            return Ok(Some(listed));
        }
    }
    Ok(None)
}

impl From<LinkedTreeRecordError> for TreeRebuildError {
    fn from(failure: LinkedTreeRecordError) -> Self {
        match failure {
            LinkedTreeRecordError::Git(failure) => Self::Git(failure),
            LinkedTreeRecordError::Resolve(failure) => Self::Records(failure),
        }
    }
}

// git's own `fatal:` line for a refusal it printed one, else the failure's own message.
fn git_words(failure: &GitError) -> String {
    if let GitError::Exited { stderr, .. } = failure
        && let Some(line) = last_fatal_line(stderr)
    {
        return line.to_owned();
    }
    failure.to_string()
}
