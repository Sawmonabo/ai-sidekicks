//! A workspace follows a moved repository or linked checkout. Admission
//! checks the same paths a bind checked, preserving the exact picked folder.

use std::path::{Path, PathBuf};

use notify::Watcher;
use serde_json::Value;
use sidekicks_contracts::repo::mount::{ExecutionMode, WorkspaceState};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::parse_stored_json_object;
use sidekicks_store::events::session::appender::SessionEventLinkage;

use super::RepoMountReattachService;
use crate::errors::{WorkspaceServiceInvariantError, WorkspaceServiceInvariantKind};
use crate::event_emitter::EmitWorkspaceEventInput;
use crate::execution_root::{ExecutionRootError, WorkspacePreparationHold, last_error_detail};
use crate::row_guards::{BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH};
use crate::run_setup_gates::execution_root::run_workspace::read_tree_at;
use crate::service::preparation::CompletedRootPreparation;
use crate::service::{WorkspaceRow, WorkspaceServiceError, root_mismatch};
use crate::trust_envelope::same_location;

// What a log line names the failed recording beside a failed admission as.
const ADMISSION_OPERATION: &str = "a moved workspace's admission";

/// Whether an admitted root finishes the workspace's preparation, or leaves its first preparation
/// to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Admission {
    /// The root becomes the workspace's root, `ready`.
    Completing,
    /// The bound folder is only checked; the first preparation makes the root later.
    FirstPreparation,
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// Admit a held workspace after its mount or checkout moved. Record
    /// a refusal as a lost root, and report other preparation failures.
    pub(crate) async fn prepare_moved_workspace_held(
        &self,
        hold: &WorkspacePreparationHold<'_>,
    ) -> Result<(), ExecutionRootError> {
        let Some(workspace) = self
            .workspaces
            .find_workspace_row(hold.workspace_id())
            .await?
        else {
            return Ok(());
        };
        let (bound_root, checkout) = read_roots(&workspace)?;
        match (workspace.state, workspace.fs_root.clone(), bound_root) {
            (WorkspaceState::Preparing, Some(root), _) => {
                // The move already wrote the new paths. A workflow-owned
                // workspace contributes no event to the session's own log.
                if !workspace.is_run_owned {
                    self.events
                        .emit_workspace_preparing(
                            EmitWorkspaceEventInput {
                                session_id: workspace.session_id,
                                workspace_id: workspace.id,
                                repo_mount_id: Some(workspace.repo_mount_id),
                                actor: None,
                            },
                            SessionEventLinkage::default(),
                        )
                        .await
                        .map_err(WorkspaceServiceError::Append)?;
                }
                self.admit_root(
                    &workspace,
                    &root,
                    checkout.as_deref(),
                    Admission::Completing,
                )
                .await
            }
            // A probe can park a bound subfolder with its old root intact.
            // Retry only that same binding when the folder becomes available.
            (WorkspaceState::RootLost, root, Some(bound_root))
                if workspace.execution_mode == ExecutionMode::BoundRoot
                    && root.as_deref().is_none_or(|old| {
                        same_location(workspace.place.as_ref(), old, &bound_root)
                    }) =>
            {
                self.workspaces
                    .begin_root_preparation(&workspace, ExecutionMode::BoundRoot, None, None)
                    .await?;
                self.admit_root(
                    &workspace,
                    &bound_root,
                    checkout.as_deref(),
                    Admission::FirstPreparation,
                )
                .await
            }
            // A stopped provisioned preparation is settled by its tree id.
            // Its stored bound folder can still name an earlier selection.
            (WorkspaceState::Preparing, None, Some(bound_root))
                if workspace.execution_mode == ExecutionMode::BoundRoot =>
            {
                self.admit_root(
                    &workspace,
                    &bound_root,
                    checkout.as_deref(),
                    Admission::FirstPreparation,
                )
                .await
            }
            (
                WorkspaceState::Preparing
                | WorkspaceState::Ready
                | WorkspaceState::RootLost
                | WorkspaceState::Archived,
                _,
                _,
            ) => Ok(()),
        }
    }

    // Admits `root` on the workspace's mount, completing the preparation there for `Completing`. A
    // refused folder ends the preparation `rootLost` with why; any other failure does too once the
    // root was dropped, and is answered. A first preparation that met a failure other than a
    // refusal is left to run again.
    async fn admit_root(
        &self,
        workspace: &WorkspaceRow,
        root: &Path,
        checkout: Option<&Path>,
        admission: Admission,
    ) -> Result<(), ExecutionRootError> {
        let admitted = async {
            let admitted = self.workspaces.admit_folder(workspace.id, root).await?;
            // A link substituted for a subfolder must not broaden a bound
            // session to its checkout root or redirect it to another tree.
            let place = workspace.place.as_ref();
            if !same_location(place, root, &admitted.execution_root)
                || checkout.is_some_and(|path| !same_location(place, path, &admitted.checkout_root))
            {
                return Err(WorkspaceServiceError::from(root_mismatch()));
            }
            if admission == Admission::Completing {
                let mount = self
                    .workspaces
                    .require_attached_mount(workspace.repo_mount_id)
                    .await?;
                let transferred = if workspace.execution_mode == ExecutionMode::ProvisionedWorktree
                {
                    let target = admitted.checkout_root.clone();
                    let mount_id = mount.id;
                    let expected = workspace.checkout_tree()?;
                    self.reads
                        .read(ReadLength::Short, move |connection| {
                            read_tree_at(connection, mount_id, &target, expected)
                        })
                        .await
                        .map_err(|error| {
                            WorkspaceServiceError::Folder(std::io::Error::other(error))
                        })?
                        .filter(|tree| tree.pending.is_none())
                } else {
                    None
                };
                let completed = CompletedRootPreparation {
                    moved_to: None,
                    applied: None,
                    mount: &mount,
                    tree: transferred.as_ref().and_then(|tree| {
                        tree.registration
                            .as_ref()
                            .map(|owner| (tree.worktree_id, owner))
                    }),
                    rebuild: None,
                    execution_root: admitted.execution_root,
                    checkout_root: admitted.checkout_root,
                    execution_mode: None,
                    bound_root: None,
                };
                self.workspaces
                    .complete_root_preparation(workspace.id, &completed)
                    .await?;
            }
            Ok::<(), WorkspaceServiceError>(())
        }
        .await;
        let Err(failure) = admitted else {
            return Ok(());
        };
        let is_refused_folder = matches!(failure, WorkspaceServiceError::Refused(_));
        if admission == Admission::FirstPreparation && !is_refused_folder {
            return Err(failure.into());
        }
        // A workspace left `preparing` with a root it may not keep would refuse every run.
        let failure = ExecutionRootError::from(failure);
        let recorded = self
            .workspaces
            .fail_root_preparation(workspace.id, &last_error_detail(&failure), None)
            .await;
        let failure = match recorded {
            Ok(()) if is_refused_folder => return Ok(()),
            Ok(()) => failure,
            Err(recording) => ExecutionRootError::Undone(Box::new(CleanupFailures::new(
                failure,
                vec![Box::new(recording)],
                ADMISSION_OPERATION,
            ))),
        };
        Err(ExecutionRootError::Preparation {
            workspace_id: workspace.id,
            failure: Box::new(failure),
        })
    }
}

fn read_roots(
    workspace: &WorkspaceRow,
) -> Result<(Option<PathBuf>, Option<PathBuf>), ExecutionRootError> {
    let members = parse_stored_json_object(&workspace.metadata).map_err(|fault| {
        ExecutionRootError::from(WorkspaceServiceInvariantError {
            message: format!(
                "workspace {} holds metadata that is no JSON object",
                workspace.id
            ),
            kind: WorkspaceServiceInvariantKind::WorkspaceRowUnprojectable,
            workspace_id: Some(workspace.id),
            source: Some(Box::new(fault)),
        })
    })?;
    let path = |key: &str| {
        members
            .get(key.split_at(2).1)
            .and_then(Value::as_str)
            .map(PathBuf::from)
    };
    Ok((
        path(BOUND_ROOT_METADATA_PATH),
        path(CHECKOUT_ROOT_METADATA_PATH),
    ))
}
