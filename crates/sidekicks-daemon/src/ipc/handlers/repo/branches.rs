//! `project.branch.list`: a project's branches for both base pickers, in the daemon's one order,
//! with how far each is ahead of and behind its upstream and the tree that has it checked out.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::repo::git_reads::{ProjectBranchCheckRequest, ProjectBranchListRequest};
use sidekicks_contracts::repo::methods::{ProjectBranchCheck, ProjectBranchList};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_workspace::git::worktree::branch_list::BranchListReader;

/// Lists branches and checks a proposed name. A mount that is not attached is refused with
/// `repoMount.notFound`. Fails the start when the method is already registered.
pub(crate) fn register_repo_branches(
    registry: &mut MethodRegistryBuilder,
    branches: Arc<BranchListReader>,
) -> Result<(), RegistrationError> {
    let checking = Arc::clone(&branches);
    registry.register::<ProjectBranchCheck, _>(
        move |request: ProjectBranchCheckRequest, _context: HandlerContext| {
            let branches = Arc::clone(&checking);
            async move { Ok(branches.check(&request).await?) }.boxed()
        },
    )?;
    registry.register::<ProjectBranchList, _>(
        move |request: ProjectBranchListRequest, _context: HandlerContext| {
            let branches = Arc::clone(&branches);
            async move { Ok(branches.read(&request.repo_mount_id).await?) }.boxed()
        },
    )
}
