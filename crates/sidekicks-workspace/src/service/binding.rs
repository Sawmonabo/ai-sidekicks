//! Admission and the guarded insert for a session's first workspace, including an imported one.

use std::borrow::Cow;
use std::path::Path;

use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, WorkspaceId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::{
    AttachedMount, BIND_WORKSPACE_SQL, WorkspaceBindTarget, WorkspaceService,
    WorkspaceServiceError, new_workspace_id, prelude,
};
use crate::event_emitter::{EmitWorkspaceEventInput, preparing_draft};
use crate::git::worktree::occupancy::FolderWriteHold;
use crate::repo::errors::RepoRefusal;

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
    /// Verifies that an existing working folder can be reused by a new session on this mount.
    pub async fn check_binding(
        &self,
        repo_mount_id: RepoMountId,
        directory: &Path,
    ) -> Result<(), WorkspaceServiceError> {
        let mount = self.require_attached_mount(repo_mount_id).await?;
        self.admit_on_healthy_mount(&mount, directory, None).await?;
        Ok(())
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
        // A bind that names no folder roots at the working tree the person attached, never at the
        // repository's main checkout.
        let picked = named_folder.unwrap_or(&mount.local_path);
        let mut admitted = self.admit_on_healthy_mount(mount, picked, None).await?;
        // Held until the insert commits, so the cleanup never deletes the checkout under it; a
        // bind that waited out a deletion there is admitted again, and holds again where its
        // checkout now is.
        let written = loop {
            let written = self
                .occupancy
                .hold_folder_for_write(
                    &self.resolver.git,
                    mount.place.as_ref(),
                    &admitted.checkout_root,
                )
                .await
                .map_err(WorkspaceServiceError::Folder)?;
            if !written.has_waited {
                break written;
            }
            let readmitted = self.admit_on_healthy_mount(mount, picked, None).await?;
            let is_same_checkout = readmitted.checkout_root == admitted.checkout_root;
            admitted = readmitted;
            if is_same_checkout {
                break written;
            }
        };
        let bound_root = if named_folder.is_some() {
            &admitted.execution_root
        } else {
            &admitted.checkout_root
        };
        let workspace_id = new_workspace_id();
        let workflow_run_text = workflow_run_id.map(|workflow_run_id| workflow_run_id.text());
        let insert = WriteStatement {
            sql: Cow::Borrowed(BIND_WORKSPACE_SQL.as_str()),
            bindings: StatementBindings::Named(vec![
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
            ]),
            expected_row_count: Some(1),
        };
        Ok(PendingBinding {
            workspace_id,
            insert,
            hold: written,
        })
    }
}
