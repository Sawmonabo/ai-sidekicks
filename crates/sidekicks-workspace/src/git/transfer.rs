//! Freeze an approved workspace into a private operation directory. Only Git objects,
//! a portable index listing and selected file contents cross the machine boundary.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::transfer::{WorkspaceTransferPreview, WorkspaceTransferSelection};

use super::process::{GitError, GitRunner};
use super::worktree::creation::WorktreeCreationError;
use super::worktree::creation::fork::ForkWorktree;
use super::worktree::kept_copy::saved_state::read_tree_head_commit;
use super::worktree::service::WorktreeServiceError;
use super::worktree::tree_records::ownership::RegisteredWorktree;
use crate::wsl::distribution_place;

mod capture;
pub(crate) mod distribution;
mod files;
mod objects;
mod restore;

const INVENTORY: &str = "inventory";
const INDEX: &str = "index";
const PACK: &str = "history.pack";

/// The location to publish with the session. Append the Git binding before its workspace.
pub struct PreparedWorkspace {
    /// Path on the owning disk.
    pub folder: PathBuf,
    /// The chosen project's execution environment.
    pub place: Option<Place>,
    /// An inert registered checkout, absent for a plain folder.
    pub tree: Option<ForkWorktree>,
}

/// A failed preparation does not authorize session activation or a second source capture.
#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    /// A later edit invalidated the selection.
    #[error("Workspace changed · Review files again")]
    Changed,
    /// A path, stage or object cannot be carried safely.
    #[error("Unsupported workspace entry · Review files or leave changes here")]
    Unsupported,
    /// An existing checkout, index, or file is not a match for this operation.
    #[error("Destination changed · Check the selected folder")]
    Conflict,
    /// The received contents disagree with the approved inventory.
    #[error("Workspace verification failed")]
    Invalid,
    /// A Git read or write failed.
    #[error("Couldn't read Git workspace")]
    Git(#[from] GitError),
    /// Reading or writing workspace files failed.
    #[error("Couldn't access workspace files")]
    File(#[from] io::Error),
    /// A worker did not finish.
    #[error("Workspace transfer interrupted")]
    Interrupted(#[from] tokio::task::JoinError),
    /// The inventory could not be read.
    #[error("Couldn't read workspace inventory")]
    Inventory(#[from] serde_json::Error),
    /// Worktree registration failed.
    #[error("Couldn't prepare worktree")]
    Worktree(#[source] Box<WorktreeCreationError>),
    /// The selected project or existing worktree is no longer available.
    #[error("Couldn't open project")]
    Project(#[source] Box<WorktreeServiceError>),
}

impl From<WorktreeCreationError> for TransferError {
    fn from(error: WorktreeCreationError) -> Self {
        Self::Worktree(Box::new(error))
    }
}

impl From<WorktreeServiceError> for TransferError {
    fn from(error: WorktreeServiceError) -> Self {
        Self::Project(Box::new(error))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    head: Option<GitObjectId>,
    pack: Option<GitObjectId>,
    files: Vec<WorkingFile>,
    lfs: Vec<Sha256Hex>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkingFile {
    path: FilesystemPath,
    content: Content,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Content {
    Deleted,
    File { digest: Sha256Hex, permissions: u32 },
}

/// The operation permitted at the locally selected root.
#[derive(Serialize, Deserialize)]
pub(crate) enum Installation {
    /// Verify and retain Git objects before reserving a tree.
    Objects,
    /// Materialize a reserved Git worktree.
    Checkout(Box<RegisteredWorktree>),
    /// Create a fresh folder in a plain project.
    Folder,
    /// Add files to a managed chat without replacing its own files.
    Chat,
}

/// List the changes and excluded names in an admitted checkout. Fail on an incomplete scan.
pub async fn preview(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    is_git: bool,
) -> Result<WorkspaceTransferPreview, TransferError> {
    if let Some(guest) = distribution_place(place) {
        return distribution::preview(git, guest, root, is_git).await;
    }
    Ok(capture::scan(git, root, is_git).await?.preview)
}

/// Read the exact commit available at the chosen destination. Fail on a missing HEAD.
pub async fn destination_head(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
) -> Result<GitObjectId, TransferError> {
    Ok(read_tree_head_commit(git, place, root)
        .await
        .map_err(io::Error::other)?)
}

/// Freeze the approved files into an empty private host folder. Refuse later changes.
/// A retry after delivery starts uses these same files, never the live checkout.
pub async fn capture(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    is_git: bool,
    selection: &WorkspaceTransferSelection,
    destination_head: Option<&GitObjectId>,
    payload: &Path,
) -> Result<(), TransferError> {
    if tokio::fs::read_dir(payload)
        .await?
        .next_entry()
        .await?
        .is_some()
    {
        return Err(TransferError::Conflict);
    }
    if let Some(guest) = distribution_place(place) {
        distribution::capture(
            git,
            guest,
            root,
            is_git,
            selection,
            destination_head,
            payload,
        )
        .await
    } else {
        capture::freeze(git, root, is_git, selection, destination_head, payload).await
    }
}

/// Install a managed chat's files in its locally created workspace. Refuse an occupied name.
pub async fn prepare_chat(
    git: &GitRunner,
    place: Option<&Place>,
    payload: &Path,
    target: &Path,
) -> Result<(), TransferError> {
    install(git, place, payload, target, Installation::Chat, false).await
}

/// Undo only files proven to belong to this chat preparation. Refuse subsequent edits.
pub async fn abort_chat(
    git: &GitRunner,
    place: Option<&Place>,
    payload: &Path,
    target: &Path,
) -> Result<(), TransferError> {
    install(git, place, payload, target, Installation::Chat, true).await
}

/// Verify the captured base before authorizing creation of a new branch.
pub(crate) async fn base(payload: &Path) -> Result<Option<GitObjectId>, TransferError> {
    Ok(files::inventory(payload).await?.head)
}

/// Restore or release the operation's own files on the project disk, refusing conflicts.
pub(crate) async fn install(
    git: &GitRunner,
    place: Option<&Place>,
    payload: &Path,
    target: &Path,
    action: Installation,
    abort: bool,
) -> Result<(), TransferError> {
    if let Some(guest) = distribution_place(place) {
        return distribution::install(git, guest, payload, target, action, abort).await;
    }
    restore::apply(git, payload, target, action, abort).await
}
