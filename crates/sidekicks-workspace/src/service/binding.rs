//! Admission and the guarded insert for a session's first workspace, including an imported one.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use sidekicks_contracts::git::hosting::ChangeRequestIdentity;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountId, VcsType, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::session::directory::SessionRequestHead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::checkout::owner_bindings;
use super::{
    AttachedMount, BIND_WORKSPACE_SQL, WorkspaceBindTarget, WorkspaceService,
    WorkspaceServiceError, new_workspace_id, prelude, root_mismatch,
};
use crate::event_emitter::{EmitWorkspaceEventInput, preparing_draft};
use crate::git::diff::checkout_head;
use crate::git::process::GitRunner;
use crate::git::process::hosting::{GitHosting, HostingError};
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::creation::fork::ForkWorktree;
use crate::git::worktree::occupancy::FolderWriteHold;
use crate::git::worktree::uncommitted::has_uncommitted_work;
use crate::repo::errors::RepoRefusal;
use crate::trust_envelope::{AdmittedExecutionRoot, same_location};

/// A workspace ready to enter the same transaction as its imported session.
/// Keep the folder hold alive until the append settles.
pub struct ImportBinding {
    /// The workspace's event and the insert that must precede it.
    pub append: (SessionEventDraft, SessionEventLinkage),
    _hold: FolderWriteHold,
}

pub(super) struct PendingBinding {
    pub(super) workspace_id: WorkspaceId,
    pub(super) insert: WriteStatement,
    pub(super) hold: FolderWriteHold,
}

fn request_refusal(message: &'static str) -> DomainError {
    DomainError::new(message, RefusalCode::GitActionUnavailable)
        .with_detail(serde_json::json!({ "fallbackAction": message }))
}

fn host_failure(error: HostingError) -> DomainError {
    request_refusal("Couldn’t verify the request · Open the latest review").with_source(error)
}

/// Recheck the actual checkout before the first run can use it. Never switch a personal
/// checkout or let its uncommitted edits obscure the selected revision.
pub(crate) async fn verify_reviewed_checkout(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    mode: ExecutionMode,
    expected: &GitObjectId,
) -> Result<(), DomainError> {
    let unreadable = || request_refusal("Couldn’t check the working folder");
    let head = checkout_head(git, place, root)
        .await
        .map_err(|error| unreadable().with_source(error))?;
    if head.as_ref() != Some(expected) {
        return Err(request_refusal("Checkout differs · Choose a new worktree"));
    }
    if mode == ExecutionMode::BoundRoot
        && has_uncommitted_work(git, place, root)
            .await
            .map_err(|error| unreadable().with_source(error))?
    {
        return Err(request_refusal(
            "Uncommitted changes · Choose a new worktree",
        ));
    }
    Ok(())
}

impl WorkspaceService {
    /// Require a remote for the exact target repository even if Git already has both objects.
    async fn request_host<'a>(
        &'a self,
        mount: &'a AttachedMount,
        folder: &'a Path,
        request: &ChangeRequestIdentity,
    ) -> Result<GitHosting<'a>, DomainError> {
        let mismatch = || request_refusal("Open the request’s repository");
        if mount.vcs_type != VcsType::Git || mount.managed_session_id.is_some() {
            return Err(mismatch());
        }
        let host = GitHosting::for_request(
            &self.resolver.git,
            mount.place.as_ref(),
            folder,
            &self.reads,
            request,
        )
        .await
        .map_err(host_failure)?;
        host.comparison_remote()
            .await
            .map_err(|error| mismatch().with_source(error))?;
        Ok(host)
    }

    /// Check the host's permanent request and viewer identities before recording a create.
    /// Refuse a stale review or an unsuitable existing checkout without consuming the draft.
    pub async fn verify_request_head(
        &self,
        repo_mount_id: RepoMountId,
        mode: ExecutionMode,
        expected: &SessionRequestHead,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        let (_, folder) = self.resolve_binding(&mount, None).await?;
        let host = self
            .request_host(&mount, &folder, &expected.request)
            .await?;
        let detail = host
            .detail(expected.request.number)
            .await
            .map_err(host_failure)?;
        if detail.url != expected.request.url
            || detail.head_commit_id != expected.head_commit_id
            || detail.review_context.request_id != expected.review_context.request_id
            || detail.review_context.viewer_id != expected.review_context.viewer_id
        {
            return Err(
                request_refusal("Request or account changed · Open the latest review").into(),
            );
        }
        if mode == ExecutionMode::BoundRoot {
            verify_reviewed_checkout(
                &self.resolver.git,
                mount.place.as_ref(),
                &folder,
                mode,
                &expected.head_commit_id,
            )
            .await?;
        }
        Ok(())
    }

    /// Resolve the live head again when the first run actually prepares its workspace.
    /// Only the host's comparison can supply fetch targets, including commits from forks.
    pub(crate) async fn load_request_head(
        &self,
        repo_mount_id: RepoMountId,
        expected: &SessionRequestHead,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        let (_, folder) = self.resolve_binding(&mount, None).await?;
        let host = self
            .request_host(&mount, &folder, &expected.request)
            .await?;
        if host.viewer().await.map_err(host_failure)? != expected.review_context.viewer_id {
            return Err(request_refusal("Account changed · Open the latest review").into());
        }
        let pair = host
            .comparison(expected.request.number)
            .await
            .map_err(host_failure)?;
        if pair.head.commit != expected.head_commit_id
            || pair.request_url.as_ref() != Some(&expected.request.url)
        {
            return Err(request_refusal("Request changed · Open the latest review").into());
        }
        Ok(())
    }

    /// The folder a new session would bind on this mount, using the attached
    /// checkout when no directory is named. Fails if the mount or folder is unavailable.
    pub async fn check_binding(
        &self,
        repo_mount_id: RepoMountId,
        directory: Option<&Path>,
    ) -> Result<PathBuf, WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        let (_, path) = self.resolve_binding(&mount, directory).await?;
        Ok(path)
    }

    /// Reusing an earlier run's folder requires the same attached mount and the same
    /// checkout on its disk. Refuse a replacement even if it occupies the same path.
    pub async fn check_recorded_binding(
        &self,
        repo_mount_id: RepoMountId,
        place: Option<&Place>,
        source: &CheckoutSource,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        if mount.place.as_ref() != place {
            return Err(root_mismatch().into());
        }
        source
            .verify_bound(&self.resolver.git, place)
            .await
            .map_err(|error| {
                if CheckoutSource::is_mismatch(&error) {
                    root_mismatch().into()
                } else {
                    WorkspaceServiceError::Folder(error)
                }
            })
    }

    // A linked checkout can have a different root from the main repository.
    async fn resolve_binding(
        &self,
        mount: &AttachedMount,
        directory: Option<&Path>,
    ) -> Result<(AdmittedExecutionRoot, PathBuf), WorkspaceServiceError> {
        let picked = directory.unwrap_or(&mount.local_path);
        let admitted = self.admit_on_healthy_mount(mount, picked, None).await?;
        let root = if directory.is_some() {
            admitted.execution_root.clone()
        } else {
            admitted.checkout_root.clone()
        };
        Ok((admitted, root))
    }

    /// Admit an imported project's working folder before the session exists. The ordinary bind
    /// guard checks that the session and mount exist inside the write that creates both rows.
    pub async fn bind_import(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        directory: &Path,
    ) -> Result<ImportBinding, WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        if mount.managed_session_id.is_some() {
            return Err(RepoRefusal::MountManaged { repo_mount_id }.into());
        }
        self.incoming(&mount, session_id, directory, None).await
    }

    /// Admit a transferred session. Publish an incoming checkout before this binding in
    /// the same transaction. A returning session leaves its previous workspace as history.
    /// Refuse a managed folder owned by another session or a changed reservation.
    pub async fn bind_transfer(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        directory: &Path,
        tree: Option<&ForkWorktree>,
    ) -> Result<ImportBinding, WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        if mount
            .managed_session_id
            .is_some_and(|owner| owner != session_id)
        {
            return Err(RepoRefusal::MountManaged { repo_mount_id }.into());
        }
        let mut binding = self.incoming(&mount, session_id, directory, tree).await?;
        binding.append.1.transactional_prelude.insert(
            0,
            WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE workspaces SET state = @archived, updated_at = @now
                WHERE session_id = @session_id AND state <> @archived AND workflow_run_id IS NULL",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@archived", <&'static str>::from(WorkspaceState::Archived)),
                    text_binding("@now", WireInstant::now().as_str()),
                    text_binding("@session_id", session_id.text().as_str()),
                ]),
                expected_row_count: None,
            },
        );
        Ok(binding)
    }

    async fn incoming(
        &self,
        mount: &AttachedMount,
        session_id: SessionId,
        directory: &Path,
        tree: Option<&ForkWorktree>,
    ) -> Result<ImportBinding, WorkspaceServiceError> {
        let repo_mount_id = mount.id;
        let target = WorkspaceBindTarget {
            session_id,
            repo_mount_id,
            execution_mode: ExecutionMode::BoundRoot,
            named_folder: Some(directory),
            workflow_run_id: None,
        };
        let binding = self.prepare_binding(mount, &target, tree).await?;
        let event = preparing_draft(EmitWorkspaceEventInput {
            session_id,
            workspace_id: binding.workspace_id,
            repo_mount_id: Some(repo_mount_id),
            actor: None,
        })
        .map_err(WorkspaceServiceError::Append)?;
        Ok(ImportBinding {
            append: (event, prelude(binding.insert)),
            _hold: binding.hold,
        })
    }

    pub(super) async fn prepare_binding(
        &self,
        mount: &AttachedMount,
        target: &WorkspaceBindTarget<'_>,
        tree: Option<&ForkWorktree>,
    ) -> Result<PendingBinding, WorkspaceServiceError> {
        let WorkspaceBindTarget {
            session_id,
            repo_mount_id,
            execution_mode,
            named_folder,
            workflow_run_id,
        } = *target;
        let (admitted, bound_root) = self.resolve_binding(mount, named_folder).await?;
        let place = mount.place.as_ref();
        let owner = self
            .bound_checkout(mount.id, place, &admitted.checkout_root, None)
            .await?;
        // A wait must not turn the chosen folder into a different checkout.
        // The insert compares the same owner again in the write transaction.
        let written = self
            .occupancy
            .hold_folder_for_write(&self.resolver.git, place, &admitted.checkout_root)
            .await
            .map_err(WorkspaceServiceError::Folder)?;
        let (current, _) = self.resolve_binding(mount, named_folder).await?;
        if !same_location(place, &current.checkout_root, &admitted.checkout_root)
            || !same_location(place, &current.execution_root, &admitted.execution_root)
        {
            return Err(super::root_mismatch().into());
        }
        let verified = self
            .bound_checkout(
                mount.id,
                place,
                &current.checkout_root,
                owner.as_ref().map(|item| item.id),
            )
            .await?;
        if owner.as_ref().map(|item| &item.registration)
            != verified.as_ref().map(|item| &item.registration)
        {
            return Err(super::root_mismatch().into());
        }
        let owner = if let Some(tree) = tree {
            if owner.is_some() {
                return Err(root_mismatch().into());
            }
            tree.require_current(&self.resolver.git)
                .await
                .map_err(|error| WorkspaceServiceError::Folder(std::io::Error::other(error)))?;
            Some(
                tree.transfer_owner(session_id, repo_mount_id, &current.checkout_root)
                    .ok_or_else(root_mismatch)?,
            )
        } else {
            verified
        };
        let workspace_id = new_workspace_id();
        let workflow_run_text = workflow_run_id.map(|workflow_run_id| workflow_run_id.text());
        let mut bindings = Vec::from(owner_bindings(owner.as_ref()));
        bindings.extend([
            text_binding("@mount_root", &mount.canonical_root.to_string_lossy()),
            text_binding("@local_path", &mount.local_path.to_string_lossy()),
            (Cow::Borrowed("@place"), place_value(place)),
            nullable_text_binding(
                "@common",
                mount
                    .common_folder_anchor
                    .as_deref()
                    .map(Path::to_string_lossy)
                    .as_deref(),
            ),
            text_binding("@id", workspace_id.text().as_str()),
            text_binding("@session_id", session_id.text().as_str()),
            text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
            text_binding("@execution_mode", <&'static str>::from(execution_mode)),
            text_binding("@bound_root", &bound_root.to_string_lossy()),
            text_binding("@checkout_root", &admitted.checkout_root.to_string_lossy()),
            nullable_text_binding(
                "@workflow_run_id",
                workflow_run_text.as_ref().map(UuidText::as_str),
            ),
            text_binding("@now", WireInstant::now().as_str()),
        ]);
        let insert = WriteStatement {
            sql: Cow::Borrowed(BIND_WORKSPACE_SQL.as_str()),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        Ok(PendingBinding {
            workspace_id,
            insert,
            hold: written,
        })
    }
}
