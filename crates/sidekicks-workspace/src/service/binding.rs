//! Admission and the guarded insert for a session's first workspace, including an imported one.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, WorkspaceId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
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
use crate::git::turn_snapshot::capture_steps::CaptureStepError;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::occupancy::FolderWriteHold;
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

impl WorkspaceService {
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
                match error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<CaptureStepError>())
                {
                    Some(CaptureStepError::CheckoutMismatch) => root_mismatch().into(),
                    _ => WorkspaceServiceError::Folder(error),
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
        let target = WorkspaceBindTarget {
            session_id,
            repo_mount_id,
            execution_mode: ExecutionMode::BoundRoot,
            named_folder: Some(directory),
            workflow_run_id: None,
        };
        let binding = self.prepare_binding(&mount, &target).await?;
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
