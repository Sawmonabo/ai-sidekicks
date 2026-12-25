//! The settling of a worktree workspace's preparation a stop cut short between its begin and its
//! end, which left it `preparing` with no root: parked `rootLost` at the daemon's tree it worked
//! in, or at the tree it was making, so the run's binding brings that tree back rather than making
//! a new one.

use notify::Watcher;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::run_workspace::{RunWorkspace, read_preparing_tree};
use super::{ExecutionRootSetupGate, RunToBind, cause_of_root, failed};
use crate::errors::WorkspaceRefusal;
use crate::execution_root::WorkspacePreparationHold;
use crate::repo::mount::reattach::RepoMountReattachError;
use crate::run_setup_gates::RunSetupGateError;

impl<W: Watcher + Send + 'static> ExecutionRootSetupGate<W> {
    /// Settles `before`'s preparation a stop cut short, `preparing` with no root while the daemon
    /// has a standing tree at the checkout it recorded, or a standing tree the preparation was
    /// making, a first creation's or a move's into a tree: `rootLost` at that tree's folder with
    /// no detail, so the binding binds or rebuilds that tree rather than making a new one. Read
    /// again under the workspace's hold, which no open bracket holds, and dropped before the
    /// follow. Answers whether it settled; fails as the reads and the move fail.
    pub(super) async fn settle_cut_preparation(
        &self,
        run: &RunToBind<'_>,
        before: &RunWorkspace,
    ) -> Result<bool, RunSetupGateError> {
        if before.cut_tree_preparation().is_none() {
            return Ok(false);
        }
        let hold = self.execution_roots.hold_preparation(before.id).await;
        let workspace = self.require_workspace(run).await?;
        self.settle_held(&hold, &workspace).await
    }

    /// Settle a recovered link before deciding if a preparation has a
    /// standing tree. Refuse a changed workspace or an unresolved claim.
    pub(super) async fn settle_held(
        &self,
        hold: &WorkspacePreparationHold<'_>,
        workspace: &RunWorkspace,
    ) -> Result<bool, RunSetupGateError> {
        let workspace_id = hold.workspace_id();
        let unavailable = || {
            RunSetupGateError::Refused(
                WorkspaceRefusal::RootUnavailable {
                    workspace_id: Some(workspace_id),
                }
                .into(),
            )
        };
        if workspace.id != workspace_id {
            return Err(unavailable());
        }
        let pending = workspace.pending_link;
        if let Some(tree) = pending {
            self.reattach
                .check_pending_links(workspace.repo_mount_id, workspace_id, tree)
                .await
                .map_err(|error| match error {
                    RepoMountReattachError::Refused(reason) => RunSetupGateError::Refused(reason),
                    failure => failed(failure),
                })?;
        }
        if workspace.cut_tree_preparation().is_none() {
            return Ok(false);
        }
        let workspace = workspace.clone();
        let tree_root = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_preparing_tree(connection, &workspace)
            })
            .await
            .map_err(failed)?;
        let Some(tree_root) = tree_root else {
            return if pending.is_some() {
                Err(unavailable())
            } else {
                Ok(false)
            };
        };
        self.workspaces
            .fail_root_preparation(workspace_id, "", Some(&tree_root))
            .await
            .map_err(|error| cause_of_root(error.into()))?;
        Ok(true)
    }
}
