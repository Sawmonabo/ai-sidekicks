//! A worktree belongs to the creation only as long as the checked-out branch,
//! the checkout, Git's record and the attached repository all agree.

use std::path::Path;

use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::statement::WriteStatement;

use super::disk::ClaimedCheckout;
use super::{WorktreeCreationError, create_failed, refused};
use crate::git::process::{GitRunner, read_git_common_folder};
use crate::git::worktree::errors::WorktreeCreateFailureReason;
use crate::git::worktree::kept_copy::saved_state::read_head_refs;
use crate::git::worktree::naming::WorktreeName;
use crate::git::worktree::rows::{AttachedMountRow, CreationBase, CreationWrite};
use crate::git::worktree::tree_records::ownership::{RegistrationRead, read_registration};
use crate::trust_envelope::same_location;

/// A tree git made, at its name, with what its checkout hook printed when it failed.
#[derive(Debug)]
pub(super) struct MadeTree {
    /// The verified checkout and Git record.
    pub(super) claim: ClaimedCheckout,
    /// The exact name that Git accepted.
    pub(super) name: WorktreeName,
    /// The immutable starting commit and whether we created its branch.
    pub(super) base: CreationBase,
    /// Diagnostic output if the checkout hook failed after creating the tree.
    pub(super) hook_output: Option<String>,
}

impl MadeTree {
    /// Fails if any part of the checkout or its attached mount changed.
    pub(super) async fn require_current(
        &self,
        git: &GitRunner,
        mount: &AttachedMountRow,
    ) -> Result<(), WorktreeCreationError> {
        require_repository(git, mount).await?;
        let current = read_registration(
            git,
            mount.place.as_ref(),
            &self.name.folder_path,
            RegistrationRead::Check,
        )
        .await
        .map_err(|error| create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error))?;
        let head = read_head_refs(git, mount.place.as_ref(), &self.name.folder_path)
            .await
            .map_err(|error| {
                create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error)
            })?;
        if current.as_ref() != Some(&self.claim.registration)
            || head.commit != self.base.commit
            || head.branch.as_deref() != Some(self.name.branch_name.as_str())
        {
            return Err(refused(
                WorktreeCreateFailureReason::ExecutionRootUnavailable,
            ));
        }
        Ok(())
    }

    /// A creation transition guarded by the exact mount and tree.
    pub(super) fn write(
        &self,
        step: CreationWrite,
        id: &WorktreeId,
        mount: &AttachedMountRow,
    ) -> WriteStatement {
        step.statement(
            id,
            mount,
            &self.name.folder_path,
            &self.claim.registration,
            &self.base,
        )
    }
}

/// Fails if the main checkout now uses any other Git directory.
pub(super) async fn require_repository(
    git: &GitRunner,
    mount: &AttachedMountRow,
) -> Result<(), WorktreeCreationError> {
    let place = mount.place.as_ref();
    let repository = Path::new(mount.canonical_root.as_str());
    let current = read_git_common_folder(git, place, repository, None)
        .await
        .map_err(|error| create_failed(WorktreeCreateFailureReason::GitInvocationFailed, error))?;
    let resolved = crate::wsl::real_path(git, place, &current)
        .await
        .map_err(WorktreeCreationError::Folder)?;
    if !mount
        .common
        .as_ref()
        .is_some_and(|path| same_location(place, path, &resolved))
    {
        return Err(refused(
            WorktreeCreateFailureReason::ExecutionRootUnavailable,
        ));
    }
    Ok(())
}
