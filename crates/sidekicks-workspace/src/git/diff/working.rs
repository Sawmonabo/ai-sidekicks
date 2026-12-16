//! Uncommitted changes, including untracked files. Only a private index receives intent-to-add
//! entries. A plain project's index starts with the session's first captured tree.

use std::io::ErrorKind;
use std::path::Path;

use sidekicks_contracts::git::local::DiffFileUnreadableReason;
use sidekicks_contracts::place::Place;

use super::{DiffError, FilePatch, OPTIONS, files};
use crate::git::index_objects::read_stage_entry;
use crate::git::process::{GitCall, GitRunner, background_read, strip_line_end};
use crate::git::turn_snapshot::refs::build_session_start_ref;
use crate::git::worktree::reads::{read_current_branch, read_tree_git_folder};

/// The name of the base and each change in checkout order. For a plain project, pass its
/// session capture folder as the Git directory.
pub async fn read_changes(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    plain: Option<&Path>,
) -> Result<(String, Vec<FilePatch>), DiffError> {
    let scratch = tempfile::tempdir()?;
    let index = scratch.path().join("index");
    let private = |arguments: &[&str]| {
        let mut call = GitCall::read(background_read(root, arguments))
            .with_environment("GIT_INDEX_FILE", &index);
        if let Some(folder) = plain {
            call = call
                .with_environment("GIT_DIR", folder)
                .with_environment("GIT_WORK_TREE", root);
        }
        call
    };
    let (base, revision) = if plain.is_some() {
        let revision = build_session_start_ref();
        git.run(place, private(&["read-tree", &revision])).await?;
        ("Session start".to_owned(), revision)
    } else {
        let folder = read_tree_git_folder(git, place, root).await?;
        let current = folder.join("index");
        if tokio::fs::try_exists(&current).await? {
            tokio::fs::copy(&current, &index).await?;
        }
        let answer = git
            .run(
                place,
                private(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]),
            )
            .await;
        let hash = match answer {
            Ok(answer) => answer.stdout,
            // An unborn branch compares to Git's empty tree in this repository's object format.
            Err(error) if error.exit_code() == Some(1) => {
                git.run(
                    place,
                    private(&["hash-object", "-t", "tree", "--stdin"]).with_input(Vec::new()),
                )
                .await?
                .stdout
            }
            Err(error) => return Err(error.into()),
        };
        let name = read_current_branch(git, place, root)
            .await?
            .unwrap_or_else(|| "HEAD".to_owned());
        (name, std::str::from_utf8(&strip_line_end(hash))?.to_owned())
    };
    let mut excludes = Vec::new();
    let conflicts = git
        .run(place, private(&["ls-files", "--unmerged", "-z"]))
        .await?;
    for row in conflicts
        .stdout
        .split(|&byte| byte == 0)
        .filter(|row| !row.is_empty())
    {
        let entry = read_stage_entry(row).ok_or(DiffError::Incomplete)?;
        let path = std::str::from_utf8(entry.path)?;
        let skip = format!(":(top,literal,exclude){path}");
        if excludes.last() != Some(&skip) {
            excludes.push(skip);
        }
    }
    let others = git
        .run(
            place,
            private(&["ls-files", "-z", "--others", "--exclude-standard"]),
        )
        .await?;
    let mut new_paths = Vec::new();
    let mut unreadable = Vec::new();
    for name in others
        .stdout
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let path = std::str::from_utf8(name)?;
        if let Some(reason) = problem(&root.join(path)).await? {
            unreadable.push(unread_path(path, b'A', reason));
        } else {
            new_paths.extend_from_slice(name);
            new_paths.push(0);
        }
    }
    if !new_paths.is_empty() {
        let add = private(&[
            "--literal-pathspecs",
            "add",
            "--intent-to-add",
            "--pathspec-file-nul",
            "--pathspec-from-file=-",
        ])
        .with_input(new_paths);
        git.run(place, add).await?;
    }
    let comparison = |options: &[&str], skip: &[String]| {
        let mut arguments = options.to_vec();
        arguments.extend([revision.as_str(), "--"]);
        arguments.extend(skip.iter().map(String::as_str));
        private(&arguments)
    };
    let output = match git.run(place, comparison(OPTIONS, &excludes)).await {
        Ok(output) => output,
        Err(error) if error.exit_code().is_some() => {
            let names = git
                .run(
                    place,
                    comparison(&["diff", "--no-renames", "--name-status", "-z"], &excludes),
                )
                .await?;
            let mut fields = names.stdout.split(|&byte| byte == 0);
            let held = excludes.len();
            while let Some(status) = fields.next().and_then(|word| word.first()) {
                let name = fields.next().ok_or(DiffError::Incomplete)?;
                let path = std::str::from_utf8(name)?;
                if let Some(reason) = problem(&root.join(path)).await? {
                    excludes.push(format!(":(top,literal,exclude){path}"));
                    unreadable.push(unread_path(path, *status, reason));
                }
            }
            if held == excludes.len() {
                return Err(error.into());
            }
            git.run(place, comparison(OPTIONS, &excludes)).await?
        }
        Err(error) => return Err(error.into()),
    };
    let mut changes = files(&output.stdout)?;
    if !unreadable.is_empty() {
        changes.extend(unreadable);
        changes.sort_by(|left, right| left.path.cmp(&right.path));
    }
    Ok((base, changes))
}

async fn problem(file: &Path) -> Result<Option<DiffFileUnreadableReason>, std::io::Error> {
    let check: Result<_, std::io::Error> = async {
        let metadata = tokio::fs::symlink_metadata(file).await?;
        if metadata.is_file() {
            tokio::fs::File::open(file).await?;
            Ok(None)
        } else if metadata.is_symlink() {
            Ok(None)
        } else {
            Ok(Some(DiffFileUnreadableReason::NotRegularFile))
        }
    }
    .await;
    match check {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            Ok(Some(DiffFileUnreadableReason::PermissionDenied))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

fn unread_path(path: &str, status: u8, reason: DiffFileUnreadableReason) -> FilePatch {
    FilePatch {
        path: path.to_owned(),
        status,
        old_path: None,
        patch: Vec::new(),
        binary: false,
        old_blob_id: None,
        new_blob_id: None,
        mode_changed: false,
        unreadable: Some(reason),
    }
}
