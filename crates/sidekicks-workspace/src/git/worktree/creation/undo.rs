//! The undo of a tree a creation or a rebuild made and no row records: its folder, its record in
//! the repository's git folder and the branch a creation made.

use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use sidekicks_contracts::place::Place;

use super::disk::{self, Task};
use crate::git::process::{GitCall, GitRunner, background_read, in_folder, read_git_common_folder};
use crate::git::worktree::naming::WorktreeName;
use crate::git::worktree::reads::{
    BRANCH_REF_PREFIX, UpstreamDistanceRead, has_branch, read_ref_heads,
};
use crate::git::worktree::rows::AttachedMountRow;
use crate::git::worktree::tree_records::{has_record_naming, remove_records_naming};

/// Undoes a tree git made that no row records: its folder and record, then the branch this call
/// made, which nothing else names. Each step runs only while what it removes is there, and the
/// branch only when `is_branch_new`; a record git left locked is removed too, since the tree is
/// this call's own. A folder `worktree remove` refuses goes only while a record of the repository
/// names it, so a folder that appeared at the name after git refused the add stays. Answers each
/// step's failure for the caller to carry.
pub(super) async fn undo_unrecorded_tree(
    git: &GitRunner,
    mount: &AttachedMountRow,
    name: &WorktreeName,
    is_branch_new: bool,
) -> Vec<Box<dyn Error + Send + Sync>> {
    let place = mount.place.as_ref();
    let repository = Path::new(mount.canonical_root.as_str());
    let mut failures = remove_unrecorded_tree(git, place, repository, &name.folder_path).await;
    if is_branch_new {
        failures.extend(delete_new_branch(git, place, repository, &name.branch_name).await);
    }
    failures
}

/// Removes the tree git made at `folder` for the repository at `repository` that no row records:
/// its folder and its record, while the folder is there, a record git left locked included. A
/// folder `worktree remove` refuses goes only while a record of the repository names it. Answers
/// each step's failure for the caller to carry.
pub(super) async fn remove_unrecorded_tree(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
) -> Vec<Box<dyn Error + Send + Sync>> {
    let mut failures: Vec<Box<dyn Error + Send + Sync>> = Vec::new();
    match crate::wsl::entry_kind(git, place, folder)
        .await
        .map(|kind| kind.is_some())
    {
        Ok(true) => {
            // Forced twice: once past the tree's changes, once past the lock a git ended before it
            // finished leaves on the record.
            let mut arguments =
                in_folder(repository, &["worktree", "remove", "--force", "--force"]);
            arguments.push(OsString::from(folder.as_os_str()));
            if let Err(remove_failure) = git.run(place, GitCall::write(arguments)).await {
                // A tree git left without its `.git` names no record git can find, so its folder
                // goes and the records naming it are found by their `gitdir`. A failed add removes
                // what it made itself, so a folder no record names is not this call's.
                match remove_tree_without_git(git, place, repository, folder).await {
                    Ok(true) => {}
                    Ok(false) => failures.push(remove_failure.into()),
                    Err(fallback_failures) => {
                        failures.push(remove_failure.into());
                        failures.extend(fallback_failures);
                    }
                }
            }
        }
        Ok(false) => {}
        Err(read_failure) => failures.push(read_failure.into()),
    }
    failures
}

/// Deletes `branch_name`, which this call made and nothing else names, while it is there. Answers
/// the read's or the deletion's failure for the caller to carry.
pub(super) async fn delete_new_branch(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    branch_name: &str,
) -> Vec<Box<dyn Error + Send + Sync>> {
    match has_branch(git, place, repository, branch_name).await {
        Ok(true) => {
            let delete_branch =
                GitCall::write(in_folder(repository, &["branch", "-D", branch_name]));
            match git.run(place, delete_branch).await {
                Ok(_) => Vec::new(),
                Err(branch_failure) => vec![branch_failure.into()],
            }
        }
        Ok(false) => Vec::new(),
        Err(read_failure) => vec![read_failure.into()],
    }
}

/// Deletes `branch_name`, which a `worktree add -b` killed before its record may have made, while
/// it still names the commit `base_ref` names and no tree has it checked out, so a branch with
/// work on it, or one moved or checked out since, stays; so does one whose base no longer
/// resolves. Answers each read's or the deletion's failure for the caller to carry.
pub(super) async fn delete_branch_left_at_base(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    branch_name: &str,
    base_ref: &str,
) -> Vec<Box<dyn Error + Send + Sync>> {
    let ref_name = format!("{BRANCH_REF_PREFIX}{branch_name}");
    let heads = match read_ref_heads(
        git,
        place,
        repository,
        &[ref_name.as_str()],
        UpstreamDistanceRead::Skipped,
    )
    .await
    {
        Ok(heads) => heads,
        Err(read_failure) => return vec![read_failure.into()],
    };
    let Some(head) = heads.get(&ref_name) else {
        return Vec::new();
    };
    if head.checked_out_at.is_some() {
        return Vec::new();
    }
    let base_commit = format!("{base_ref}^{{commit}}");
    let base = git
        .run(
            place,
            GitCall::read(background_read(
                repository,
                &["rev-parse", "--verify", "--quiet", base_commit.as_str()],
            )),
        )
        .await;
    let base = match base {
        Ok(output) => output.stdout,
        Err(failure) if failure.exit_code().is_some() => return Vec::new(),
        Err(failure) => return vec![failure.into()],
    };
    if base.trim_ascii() != head.commit.as_bytes() {
        return Vec::new();
    }
    delete_new_branch(git, place, repository, branch_name).await
}

/// Removes what a `worktree add` killed between its record's lock and its `gitdir` left: the
/// tree's folder while it is empty, as git leaves it there, then the record at `record_folder`. A
/// folder holding anything is not git's alone, so it stays. Answers each step's failure for the
/// caller to carry.
pub(super) async fn remove_tree_being_added(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    record_folder: &Path,
) -> Vec<Box<dyn Error + Send + Sync>> {
    if let Some(Place::Wsl(place)) = place {
        return match disk::request::<Vec<String>>(
            git,
            place,
            Task::UndoAdding(folder.into(), record_folder.into()),
        )
        .await
        {
            Ok(errors) => errors.into_iter().map(Into::into).collect(),
            Err(error) => vec![error.into()],
        };
    }
    match tokio::fs::remove_dir(folder).await {
        Ok(()) => {}
        Err(failure)
            if matches!(
                failure.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) => {}
        Err(failure) => return vec![failure.into()],
    }
    match sidekicks_std::file::remove_tree_awaited(record_folder).await {
        Ok(()) => Vec::new(),
        Err(failure) => vec![failure.into()],
    }
}

// Removes the tree at `folder`, then every record of the repository at `repository` naming it,
// while one does: answers `false`, removing nothing, when none names it. Fails with each step's
// failure.
pub(super) async fn remove_tree_without_git(
    git: &GitRunner,
    place: Option<&Place>,
    repository: &Path,
    folder: &Path,
) -> Result<bool, Vec<Box<dyn Error + Send + Sync>>> {
    if let Some(Place::Wsl(place)) = place {
        return disk::request::<Result<bool, Vec<String>>>(
            git,
            place,
            Task::Remove(repository.into(), folder.into()),
        )
        .await
        .map_err(|error| vec![error.into()])?
        .map_err(|errors| errors.into_iter().map(Into::into).collect());
    }
    let common_folder = read_git_common_folder(git, place, repository, None)
        .await
        .map_err(|read_failure| vec![read_failure.into()])?;
    if !has_record_naming(&common_folder, folder)
        .await
        .map_err(|read_failure| vec![read_failure.into()])?
    {
        return Ok(false);
    }
    sidekicks_std::file::remove_tree_awaited(folder)
        .await
        .map_err(|folder_failure| vec![folder_failure.into()])?;
    let record_failures = remove_records_naming(&common_folder, folder).await;
    if record_failures.is_empty() {
        Ok(true)
    } else {
        Err(record_failures.into_iter().map(Into::into).collect())
    }
}
