//! Place the private payload under the existing host data mount. Only the owning guest
//! reads checkout files and Git objects or interprets the local installation receipt.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::transfer::{WorkspaceTransferPreview, WorkspaceTransferSelection};
use sidekicks_platforms::wsl::{self, WslStream};

use super::{Installation, TransferError, capture, restore};
use crate::git::process::GitRunner;
use crate::wsl::{Request, Work, mounted, require_absolute};

/// Workspace transfer requests use the existing private workspace channel.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Inspect a source.
    Preview(PathBuf, bool),
    /// Capture the approved selection into host storage.
    Capture(PathBuf, bool, Option<GitObjectId>, PathBuf),
    /// Restore the chosen state or undo a preparation.
    Install(PathBuf, PathBuf, Installation, bool),
}

pub(super) async fn preview(
    git: &GitRunner,
    guest: &WslPlace,
    root: &Path,
    is_git: bool,
) -> Result<WorkspaceTransferPreview, TransferError> {
    let task = Task::Preview(root.to_owned(), is_git);
    Ok(git
        .guest_read(guest, &Request(Work::Transfer(task)))
        .await?)
}

pub(super) async fn capture(
    git: &GitRunner,
    guest: &WslPlace,
    root: &Path,
    is_git: bool,
    selection: &WorkspaceTransferSelection,
    head: Option<&GitObjectId>,
    payload: &Path,
) -> Result<(), TransferError> {
    let task = Task::Capture(
        root.to_owned(),
        is_git,
        head.cloned(),
        wsl::data_relative(git.spawner(), payload)?,
    );
    let mut stream = git
        .guest_stream(guest, &Request(Work::Transfer(task)))
        .await?;
    stream.reply(selection).await?;
    Ok(stream.read_reply().await?)
}

pub(super) async fn install(
    git: &GitRunner,
    guest: &WslPlace,
    payload: &Path,
    target: &Path,
    action: Installation,
    abort: bool,
) -> Result<(), TransferError> {
    let task = Task::Install(
        target.to_owned(),
        wsl::data_relative(git.spawner(), payload)?,
        action,
        abort,
    );
    Ok(git
        .guest_read(guest, &Request(Work::Transfer(task)))
        .await?)
}

/// Resolve private storage on this guest before opening any working file.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let data = &wsl::guest_folders(git.spawner())?.mounted_data;
    match task {
        Task::Preview(root, is_git) => {
            require_absolute(&root)?;
            let scan = capture::scan(git, &root, is_git)
                .await
                .map_err(io::Error::other)?;
            return stream.reply(&scan.preview).await;
        }
        Task::Capture(root, is_git, head, path) => {
            require_absolute(&root)?;
            let selection = stream.read_reply().await?;
            capture::freeze(
                git,
                &root,
                is_git,
                &selection,
                head.as_ref(),
                &mounted(data, &path)?,
            )
            .await
        }
        Task::Install(root, path, action, abort) => {
            require_absolute(&root)?;
            restore::apply(git, &mounted(data, &path)?, &root, action, abort).await
        }
    }
    .map_err(io::Error::other)?;
    stream.reply(&()).await
}
