//! The settling of a worktree workspace's preparation a stop cut short between its begin and its
//! end, which left it `preparing` with no root: parked `rootLost` at the daemon's tree it worked
//! in, or at the tree it was making, so the run's binding brings that tree back rather than making
//! a new one.

use notify::Watcher;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::run_workspace::{RunWorkspace, read_standing_tree_root, read_tree_at};
use super::{ExecutionRootSetupGate, RunToBind, cause_of_root, failed};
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
        let _hold = self.execution_roots.hold_preparation(before.id).await;
        let workspace = self.require_workspace(run).await?;
        let Some(checkout_root) = workspace
            .cut_tree_preparation()
            .filter(|_| workspace.id == before.id)
        else {
            return Ok(false);
        };
        let folder = checkout_root.to_path_buf();
        let preparing = workspace.preparing_worktree_id;
        let tree_root = self
            .reads
            .read(ReadLength::Short, move |connection| {
                if read_tree_at(connection, &folder)?.is_some() {
                    return Ok(Some(folder));
                }
                match preparing {
                    Some(worktree_id) => read_standing_tree_root(connection, worktree_id),
                    None => Ok(None),
                }
            })
            .await
            .map_err(failed)?;
        let Some(tree_root) = tree_root else {
            return Ok(false);
        };
        self.workspaces
            .fail_root_preparation(workspace.id, "", Some(&tree_root))
            .await
            .map_err(|error| cause_of_root(error.into()))?;
        Ok(true)
    }
}
