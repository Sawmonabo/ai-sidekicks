//! Linux worktree folders and Git records stay together. The Windows daemon owns the
//! reservation, row and event append, and orders operations on each repository.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::wsl::{self, WslStream};

use super::{rebuild, undo};
use crate::git::process::GitRunner;
use crate::git::worktree::naming::worktrees_folder;
use crate::git::worktree::tree_records::{self, RecordBeingAdded};
use crate::wsl::{Request, Work, require_absolute};

/// Worktree actions on a distribution's own Git records.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    Root,
    EnsureParent(PathBuf),
    Names(PathBuf, PathBuf),
    Adding(PathBuf, PathBuf),
    UndoAdding(PathBuf, PathBuf),
    Remove(PathBuf, PathBuf),
    Rebuild(PathBuf, PathBuf, String),
}

/// Performs one operation. Only records that Git itself identifies as this tree's are removed.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let root = worktrees_folder(&crate::wsl::folders::home(git.spawner())?);
    match task {
        Task::Root => stream.reply(&root).await,
        Task::EnsureParent(folder) => {
            require_absolute(&folder)?;
            if folder.parent() != Some(root.as_path()) {
                return Err(io::Error::other(
                    "worktree project is outside the worktrees folder",
                ));
            }
            tokio::fs::create_dir_all(folder).await?;
            stream.reply(&()).await
        }
        Task::Names(common, tree) => {
            require_absolute(&common)?;
            require_absolute(&tree)?;
            stream
                .reply(&tree_records::has_record_naming(&common, &tree).await?)
                .await
        }
        Task::Adding(common, tree) => {
            require_absolute(&common)?;
            require_absolute(&tree)?;
            stream
                .reply(
                    &tree_records::find_record_being_added(&common, &tree)
                        .await
                        .map_err(io::Error::other)?,
                )
                .await
        }
        Task::UndoAdding(tree, record) => {
            require_absolute(&record)?;
            require_tree(&root, &tree)?;
            let failures = undo::remove_tree_being_added(git, None, &tree, &record).await;
            stream.reply(&describe(failures)).await
        }
        Task::Remove(repository, tree) => {
            require_absolute(&repository)?;
            require_absolute(&tree)?;
            let result = undo::remove_tree_without_git(git, None, &repository, &tree)
                .await
                .map_err(describe);
            stream.reply(&result).await
        }
        Task::Rebuild(repository, tree, branch) => {
            require_absolute(&repository)?;
            require_tree(&root, &tree)?;
            let head = rebuild::rebuild_tree(git, None, &repository, &tree, &branch)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&head).await
        }
    }
}

fn require_tree(root: &Path, tree: &Path) -> io::Result<()> {
    if !crate::git::worktree::naming::is_named_worktree_folder(root, tree) {
        return Err(io::Error::other("invalid worktree folder"));
    }
    Ok(())
}

fn describe(errors: Vec<Box<dyn std::error::Error + Send + Sync>>) -> Vec<String> {
    errors
        .into_iter()
        .map(|error| sidekicks_std::error_description::describe_error(error.as_ref()))
        .collect()
}

pub(super) async fn request<T: serde::de::DeserializeOwned>(
    git: &GitRunner,
    place: &WslPlace,
    task: Task,
) -> io::Result<T> {
    wsl::request(git.spawner(), place, &Request(Work::Creation(task))).await
}

/// The worktrees folder under the home that owns this project.
pub(crate) async fn root(
    git: &GitRunner,
    place: Option<&Place>,
    native: &Path,
) -> io::Result<PathBuf> {
    match place {
        Some(Place::Wsl(place)) => request(git, place, Task::Root).await,
        _ => Ok(native.into()),
    }
}

pub(super) async fn ensure_parent(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> io::Result<()> {
    match place {
        Some(Place::Wsl(place)) => request(git, place, Task::EnsureParent(folder.into())).await,
        _ => tokio::fs::create_dir_all(folder).await,
    }
}

pub(super) async fn has_record_naming(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
    tree: &Path,
) -> io::Result<bool> {
    match place {
        Some(Place::Wsl(place)) => {
            request(git, place, Task::Names(common.into(), tree.into())).await
        }
        _ => tree_records::has_record_naming(common, tree).await,
    }
}

pub(super) async fn find_record_being_added(
    git: &GitRunner,
    place: Option<&Place>,
    common: &Path,
    tree: &Path,
) -> io::Result<RecordBeingAdded> {
    match place {
        Some(Place::Wsl(place)) => {
            request(git, place, Task::Adding(common.into(), tree.into())).await
        }
        _ => tree_records::find_record_being_added(common, tree)
            .await
            .map_err(io::Error::other),
    }
}
