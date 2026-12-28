//! Freeze an approved workspace into a private operation directory. Only Git objects,
//! a portable index listing and selected file contents cross the machine boundary.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::transfer::{WorkspaceTransferPreview, WorkspaceTransferSelection};
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio_util::sync::CancellationToken;

use super::process::{GitError, GitRunner};
use super::turn_snapshot::source::CheckoutSource;
use super::worktree::creation::WorktreeCreationError;
use super::worktree::creation::fork::ForkWorktree;
use super::worktree::kept_copy::saved_state::read_tree_head_commit;
use super::worktree::service::WorktreeServiceError;
use super::worktree::tree_records::ownership::RegisteredWorktree;
use crate::working_folder::SessionWorkingFolder;
use crate::wsl::distribution_place;

mod capture;
pub(crate) mod distribution;
mod files;
mod objects;
mod payload;
mod restore;
pub use files::relative;
pub use payload::WorkspacePayload;

/// The receiver's original installation proof for a prepared folder or checkout.
pub const WORKSPACE_RECEIPT: &str = restore::RECEIPT;

/// Additional local ancestry proof for a workspace installing LFS objects.
pub const LFS_RECEIPT: &str = restore::LFS_ROOT;

/// Verified directory and document listing retained for interrupted rollback.
pub const INVENTORY: &str = "inventory";
/// Portable index listing used when checking or undoing a prepared Git tree.
pub const INDEX: &str = "index";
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
    excluded: Option<GitObjectId>,
    execution: Option<FilesystemPath>,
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
    Objects(PathBuf),
    /// Materialize a reserved Git worktree.
    Checkout(Box<RegisteredWorktree>),
    /// Create a fresh folder in a plain project.
    Folder,
    /// Create a managed repository at the selected mount root.
    Chat,
}

/// Verify the recorded checkout, common Git folder and execution subfolder on their
/// owning disk. A changed root or a replaced registration invalidates this offer.
pub async fn checkout_identity(
    git: &GitRunner,
    reads: &DatabaseReadPool,
    folder: &SessionWorkingFolder,
) -> Result<Sha256Hex, TransferError> {
    let repo = folder.repository.as_ref().ok_or(TransferError::Changed)?;
    let source = CheckoutSource::project(git, reads, folder)
        .await?
        .ok_or(TransferError::Changed)?;
    if source.is_ambiguous() || repo.project_id.is_none() {
        return Err(TransferError::Changed);
    }
    let proof = source
        .identity_binding(repo.lineage_id, &source.execution_root)
        .ok_or(TransferError::Changed)?;
    let bytes = serde_json::to_vec(&(
        repo.repo_mount_id,
        repo.workspace_id,
        &folder.place,
        &source.checkout_root,
        source.common(),
        proof,
    ))?;
    Ok(files::hex(&Sha256::digest(bytes)))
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
    capture::preview(git, root, is_git).await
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

/// Freeze the approved files into an empty private host folder. Return a fingerprint
/// of the actual selected working bytes to verify again before handing off ownership.
pub async fn capture(
    git: &GitRunner,
    folder: &SessionWorkingFolder,
    selection: Option<&WorkspaceTransferSelection>,
    destination: Option<&GitObjectId>,
    payload: &WorkspacePayload,
) -> Result<Sha256Hex, TransferError> {
    if selection.is_some() != (folder.shape == SessionShape::Project) {
        return Err(TransferError::Changed);
    }
    let (root, is_git) = source(folder)?;
    let place = folder.place.as_ref();
    let execution = folder
        .working_folder
        .as_deref()
        .ok_or(TransferError::Changed)?;
    let nested = if is_git && execution != root {
        let name = ForkWorktree::git_name(
            place,
            root,
            execution.to_str().ok_or(TransferError::Unsupported)?,
        )
        .ok_or(TransferError::Changed)?;
        let path = FilesystemPath::new(name).map_err(io::Error::other)?;
        files::relative(&path)?;
        Some(path)
    } else {
        None
    };
    payload.check()?;
    if tokio::fs::read_dir(payload.path())
        .await?
        .next_entry()
        .await?
        .is_some()
    {
        return Err(TransferError::Conflict);
    }
    let input = capture::Input {
        is_git,
        destination: destination.cloned(),
        execution: nested,
    };
    let digest = if let Some(guest) = distribution_place(place) {
        distribution::capture(git, guest, root, input, selection, payload).await?
    } else {
        capture::freeze(git, root, input, selection, payload).await?
    };
    payload.check()?;
    Ok(digest)
}

/// The root containing the files in this transfer. Managed chats carry their own
/// working directory, independent of any Git project surrounding the chat.
pub fn source(folder: &SessionWorkingFolder) -> Result<(&Path, bool), TransferError> {
    let repository = folder.repository.as_ref().ok_or(TransferError::Changed)?;
    let working = folder
        .working_folder
        .as_deref()
        .ok_or(TransferError::Changed)?;
    if repository.is_project() != (folder.shape == SessionShape::Project)
        || !crate::trust_envelope::is_contained_at(
            folder.place.as_ref(),
            working,
            repository.checkout(),
        )
    {
        return Err(TransferError::Changed);
    }
    let git = repository.is_project()
        && repository.vcs_type == sidekicks_contracts::repo::mount::VcsType::Git;
    Ok((if git { repository.checkout() } else { working }, git))
}

/// Read the same selection as capture, ignoring unrelated unselected files. A chat
/// selects every non-ignored file, including newly appearing files.
pub async fn fingerprint(
    git: &GitRunner,
    folder: &SessionWorkingFolder,
    selection: Option<&WorkspaceTransferSelection>,
    cancel: &CancellationToken,
) -> Result<Sha256Hex, TransferError> {
    if selection.is_some() != (folder.shape == SessionShape::Project) {
        return Err(TransferError::Changed);
    }
    let (root, is_git) = source(folder)?;
    if let Some(guest) = distribution_place(folder.place.as_ref()) {
        distribution::fingerprint(git, guest, root, is_git, selection, cancel).await
    } else {
        capture::fingerprint(git, root, is_git, selection, cancel).await
    }
}

/// Every verified chat entry is a regular document. Its private Git
/// directory is initialized locally and is never part of the inventory.
pub(crate) async fn chat_document_count(payload: &WorkspacePayload) -> Result<u64, TransferError> {
    Ok(files::inventory(payload).await?.files.len() as u64)
}

/// Install or release a single operation's child of the selected plain project.
pub(crate) async fn folder_files(
    git: &GitRunner,
    place: Option<&Place>,
    payload: &WorkspacePayload,
    parent: &Path,
    transfer_id: SessionTransferId,
    abort: bool,
) -> Result<PathBuf, TransferError> {
    let target = crate::wsl::join(place, parent, &format!("session-{transfer_id}"));
    install(git, place, payload, &target, Installation::Folder, abort).await?;
    Ok(target)
}

/// Read the base commit and original execution path relative to the new worktree.
pub(crate) async fn base(
    payload: &WorkspacePayload,
) -> Result<(Option<GitObjectId>, Option<FilesystemPath>), TransferError> {
    payload.check()?;
    let inventory = files::inventory(payload).await?;
    if let Some(path) = &inventory.execution {
        files::relative(path)?;
    }
    Ok((inventory.head, inventory.execution))
}

/// Restore or release the operation's own files on the project disk, refusing conflicts.
pub(crate) async fn install(
    git: &GitRunner,
    place: Option<&Place>,
    payload: &WorkspacePayload,
    target: &Path,
    action: Installation,
    abort: bool,
) -> Result<(), TransferError> {
    payload.check()?;
    if let Some(guest) = distribution_place(place) {
        distribution::install(git, guest, payload, target, action, abort).await?;
    } else {
        restore::apply(git, payload, target, action, abort).await?;
    }
    payload.check()?;
    Ok(())
}
