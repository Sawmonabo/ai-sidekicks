//! Place the private payload under the existing host data mount. Only the owning guest
//! reads checkout files and Git objects or interprets the local installation receipt.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::transfer::{WorkspaceTransferPreview, WorkspaceTransferSelection};
use sidekicks_platforms::wsl::{self, WslStream};
use tokio_util::sync::CancellationToken;

use super::{Installation, TransferError, WorkspacePayload, capture, restore};
use crate::git::process::GitRunner;
use crate::wsl::{Request, Work, mounted, require_absolute};

/// Workspace transfer requests use the existing private workspace channel.
#[derive(Serialize, Deserialize)]
pub(crate) enum Task {
    /// Inspect a source.
    Preview(PathBuf, bool),
    /// Capture the approved selection into host storage.
    Capture(PathBuf, capture::Input, PathBuf),
    /// Verify the approved source before cutover.
    Fingerprint(PathBuf, bool),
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
    input: capture::Input,
    selection: Option<&WorkspaceTransferSelection>,
    payload: &WorkspacePayload,
) -> Result<Sha256Hex, TransferError> {
    let task = Task::Capture(
        root.to_owned(),
        input,
        wsl::data_relative(git.spawner(), payload.path())?,
    );
    let mut stream = git
        .guest_stream(guest, &Request(Work::Transfer(task)))
        .await?;
    stream.reply(&selection).await?;
    finish(stream, &payload.cancel).await
}

pub(super) async fn fingerprint(
    git: &GitRunner,
    guest: &WslPlace,
    root: &Path,
    is_git: bool,
    selection: Option<&WorkspaceTransferSelection>,
    cancel: &CancellationToken,
) -> Result<Sha256Hex, TransferError> {
    let task = Task::Fingerprint(root.to_owned(), is_git);
    let mut stream = git
        .guest_stream(guest, &Request(Work::Transfer(task)))
        .await?;
    stream.reply(&selection).await?;
    finish(stream, cancel).await
}

pub(super) async fn install(
    git: &GitRunner,
    guest: &WslPlace,
    payload: &WorkspacePayload,
    target: &Path,
    action: Installation,
    abort: bool,
) -> Result<(), TransferError> {
    let task = Task::Install(
        target.to_owned(),
        wsl::data_relative(git.spawner(), payload.path())?,
        action,
        abort,
    );
    let stream = git
        .guest_stream(guest, &Request(Work::Transfer(task)))
        .await?;
    finish(stream, &payload.cancel).await
}

// On cancellation, wait for the guest's current mutation to settle before releasing
// the operation lock. A canceled frame read resumes at the same byte.
async fn finish<T: serde::de::DeserializeOwned>(
    mut stream: WslStream,
    cancel: &CancellationToken,
) -> Result<T, TransferError> {
    tokio::select! {
        result = stream.read_reply() => Ok(result?),
        () = cancel.cancelled() => {
            stream.reply(&()).await?;
            Ok(stream.read_reply().await?)
        }
    }
}

async fn complete<T: Serialize>(
    mut stream: WslStream,
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T, TransferError>>,
) -> io::Result<()> {
    tokio::pin!(work);
    let result = tokio::select! {
        result = &mut work => result,
        _ = stream.read_reply::<()>() => {
            cancel.cancel();
            work.await
        }
    }
    .map_err(io::Error::other)?;
    stream.reply(&result).await
}

/// Resolve private storage on this guest before opening any working file.
pub(crate) async fn serve(git: &GitRunner, task: Task, mut stream: WslStream) -> io::Result<()> {
    let data = &wsl::guest_folders(git.spawner())?.mounted_data;
    let cancel = CancellationToken::new();
    match task {
        Task::Preview(root, is_git) => {
            require_absolute(&root)?;
            let scan = capture::scan(git, &root, is_git, &cancel)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&scan.preview).await
        }
        Task::Capture(root, input, path) => {
            require_absolute(&root)?;
            let selection: Option<WorkspaceTransferSelection> = stream.read_reply().await?;
            let owner = WorkspacePayload::mounted(mounted(data, &path)?, cancel.clone())?;
            complete(
                stream,
                &cancel,
                capture::freeze(git, &root, input, selection.as_ref(), &owner),
            )
            .await
        }
        Task::Fingerprint(root, is_git) => {
            require_absolute(&root)?;
            let selection: Option<WorkspaceTransferSelection> = stream.read_reply().await?;
            complete(
                stream,
                &cancel,
                capture::fingerprint(git, &root, is_git, selection.as_ref(), &cancel),
            )
            .await
        }
        Task::Install(root, path, action, abort) => {
            require_absolute(&root)?;
            let owner = WorkspacePayload::mounted(mounted(data, &path)?, cancel.clone())?;
            complete(
                stream,
                &cancel,
                restore::apply(git, &owner, &root, action, abort),
            )
            .await
        }
    }
}
