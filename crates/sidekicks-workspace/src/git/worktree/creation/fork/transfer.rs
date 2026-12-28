//! Session transfers reserve a registered branch without running the normal checkout or setup.
//! A retry reopens the same reservation. Only the session activation can bind it.

use std::collections::HashMap;
use std::io;
use std::path::Path;

use notify::Watcher;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::transfer::SessionTransferId;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};

use super::{
    CreateWorktreeInput, ForkWorktree, MadeTree, NameCollision, WorktreeCreator,
    WorktreeNameRequest,
};
use crate::git::process::GitRunner;
use crate::git::transfer::{
    self, Installation, PreparedWorkspace, TransferError, WorkspacePayload,
};
use crate::git::worktree::creation::disk::ClaimedCheckout;
use crate::git::worktree::creation::ownership::require_repository;
use crate::git::worktree::errors::WorktreeRefusal;
use crate::git::worktree::naming::WorktreeName;
use crate::git::worktree::rows::{AttachedMountRow, CreationBase, CreationWrite};
use crate::git::worktree::service::WorktreeServiceError;
use crate::git::worktree::tree_records::ownership::RegisteredWorktree;
use crate::service::checkout::CheckoutOwner;

impl ForkWorktree {
    async fn transfer_files(
        &self,
        git: &GitRunner,
        payload: &WorkspacePayload,
        abort: bool,
    ) -> Result<(), TransferError> {
        self.require_current(git).await?;
        let registered = RegisteredWorktree {
            common: self.mount.common.clone().ok_or(TransferError::Conflict)?,
            registration: self.tree.claim.registration.clone(),
        };
        transfer::install(
            git,
            self.mount.place.as_ref(),
            payload,
            self.folder(),
            Installation::Checkout(Box::new(registered)),
            abort,
        )
        .await?;
        self.require_current(git).await?;
        Ok(())
    }

    /// Return the exact registration admitted by this transfer, never an ordinary fork's.
    pub(crate) fn transfer_owner(
        &self,
        session: SessionId,
        mount: RepoMountId,
        directory: &Path,
    ) -> Option<CheckoutOwner> {
        (self.input.session_id == session
            && self.mount.id == mount
            && self.tree.base.transfer
            && self.folder() == directory)
            .then(|| CheckoutOwner {
                id: self.id(),
                repository: self.mount.canonical_root.as_str().into(),
                mount,
                checkout: self.folder().into(),
                base_branch: self.tree.base.commit.as_str().to_owned(),
                head_branch: self.tree.name.branch_name.clone(),
                registration: self.tree.claim.registration.clone(),
            })
    }
}

impl<W: Watcher + Send + 'static> WorktreeCreator<W> {
    /// Record rollback intent after verifying the base and mount, before any workspace write.
    /// Fail on a rejected marker, a moved repository, an occupied folder or a conflicting retry.
    pub async fn prepare_transfer<E: From<TransferError>>(
        &self,
        session_id: SessionId,
        project_id: ProjectId,
        repo_mount_id: RepoMountId,
        payload: &WorkspacePayload,
        transfer_id: SessionTransferId,
        mark_preparing: impl Future<Output = Result<(), E>>,
    ) -> Result<PreparedWorkspace, E> {
        let mount = self.transfer_mount(project_id, repo_mount_id).await?;
        let place = mount.place.clone();
        let root = Path::new(mount.canonical_root.as_str());
        let git = &self.deps.git;
        let (head, execution) = transfer::base(payload).await?;
        if head.is_some() != mount.common.is_some() {
            return Err(TransferError::Conflict.into());
        }
        mark_preparing.await?;
        let Some(head) = head else {
            let folder =
                transfer::folder_files(git, place.as_ref(), payload, root, transfer_id, false)
                    .await?;
            return Ok(PreparedWorkspace {
                folder,
                place,
                tree: None,
            });
        };
        let pending = self
            .transfer_tree(mount, session_id, transfer_id, head, Some(payload))
            .await?
            .ok_or(TransferError::Conflict)?;
        pending.transfer_files(git, payload, false).await?;
        let folder = match execution {
            Some(relative) => crate::wsl::join(place.as_ref(), pending.folder(), relative.as_str()),
            None => pending.folder().to_owned(),
        };
        Ok(PreparedWorkspace {
            folder,
            place,
            tree: Some(pending),
        })
    }

    /// Release an unbound transfer after cancellation. Fail closed if a different session,
    /// an existing run, changed work or a committed binding holds the folder.
    pub async fn abort_transfer(
        &self,
        session_id: SessionId,
        project_id: ProjectId,
        repo_mount_id: RepoMountId,
        payload: &WorkspacePayload,
        transfer_id: SessionTransferId,
    ) -> Result<(), TransferError> {
        let mount = self.transfer_mount(project_id, repo_mount_id).await?;
        let place = mount.place.clone();
        let git = &self.deps.git;
        let Some(head) = transfer::base(payload).await?.0 else {
            if mount.common.is_some() {
                return Err(TransferError::Conflict);
            }
            let root = Path::new(mount.canonical_root.as_str());
            transfer::folder_files(git, place.as_ref(), payload, root, transfer_id, true).await?;
            return Ok(());
        };
        let Some(pending) = self
            .transfer_tree(mount, session_id, transfer_id, head, None)
            .await?
        else {
            return Ok(());
        };
        pending.transfer_files(git, payload, true).await?;
        if let Some(error) = self.discard_fork(pending).await.into_iter().next() {
            return Err(io::Error::other(error).into());
        }
        Ok(())
    }

    async fn transfer_mount(
        &self,
        project: ProjectId,
        mount: RepoMountId,
    ) -> Result<AttachedMountRow, TransferError> {
        let selected = self.deps.worktrees.require_attached_mount(&mount).await?;
        if selected.project_id != project {
            return Err(TransferError::Conflict);
        }
        Ok(selected)
    }

    async fn import_transfer(
        &self,
        mount: &AttachedMountRow,
        payload: &WorkspacePayload,
        folder: std::path::PathBuf,
    ) -> Result<(), TransferError> {
        let git = &self.deps.git;
        require_repository(git, mount).await?;
        transfer::install(
            git,
            mount.place.as_ref(),
            payload,
            Path::new(mount.canonical_root.as_str()),
            Installation::Objects(folder),
            false,
        )
        .await?;
        require_repository(git, mount).await?;
        payload.check()?;
        Ok(())
    }

    async fn transfer_tree(
        &self,
        mount: AttachedMountRow,
        session_id: SessionId,
        transfer_id: SessionTransferId,
        head: GitObjectId,
        payload: Option<&WorkspacePayload>,
    ) -> Result<Option<ForkWorktree>, TransferError> {
        let id = WorktreeId::new(transfer_id.text().as_str()).map_err(io::Error::other)?;
        let base_ref = GitRefName::new(head.as_str().to_owned()).map_err(io::Error::other)?;
        let input = CreateWorktreeInput {
            cancel_before_queue: None,
            worktree_id: id,
            session_id,
            repo_mount_id: mount.id,
            run_id: None,
            name: WorktreeNameRequest::Tail(format!("transfer-{}", &transfer_id.to_string()[..8])),
            on_collision: NameCollision::Suffix,
            base_ref: Some(base_ref.clone()),
            carry_uncommitted_from: None,
            actor: None,
            correlation_id: None,
        };
        let tree = match self.deps.worktrees.require_worktree(&id).await {
            Ok(row) => {
                if row.created_by_session_id != session_id
                    || row.repo_mount_id != mount.id
                    || row.place != mount.place
                    || row.base_ref != base_ref
                {
                    return Err(TransferError::Conflict);
                }
                if payload.is_none() && row.state == WorktreeState::Failed {
                    return Ok(None);
                }
                if row.state != WorktreeState::Creating {
                    return Err(TransferError::Conflict);
                }
                let tree = MadeTree {
                    claim: ClaimedCheckout {
                        registration: row.registration.ok_or(TransferError::Conflict)?,
                        held: None,
                    },
                    name: WorktreeName {
                        branch_name: row.branch_name.as_str().to_owned(),
                        folder_path: row.fs_root.as_str().into(),
                        tail: String::new(),
                    },
                    base: CreationBase {
                        commit: head,
                        created_branch: true,
                        transfer: true,
                    },
                    hook_output: None,
                };
                // Check the durable creation base before any write to an existing reservation.
                self.deps
                    .writer
                    .write(vec![tree.write(CreationWrite::Rollback, &id, &mount)])
                    .await
                    .map_err(io::Error::other)?;
                if let Some(payload) = payload {
                    self.import_transfer(&mount, payload, tree.name.folder_path.clone())
                        .await?;
                }
                tree
            }
            Err(WorktreeServiceError::Refused(WorktreeRefusal::NotFound { .. })) => {
                let Some(payload) = payload else {
                    return Ok(None);
                };
                let plan = self.name_plan(&input, &mount).await?;
                // Reserve enough bytes for every collision suffix the same
                // plan could choose after the objects have been installed.
                self.import_transfer(&mount, payload, plan.name_at(u32::MAX).folder_path)
                    .await?;
                self.begin_tree(&input, &mount, &base_ref, None, Some(plan))
                    .await?
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Some(ForkWorktree {
            input,
            mount,
            tree,
            conversions: HashMap::new(),
        }))
    }
}
