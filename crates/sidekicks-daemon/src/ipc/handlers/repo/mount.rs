//! The folder verbs attach, inspect, initialize Git, move or detach a project's folder.

use std::path::Path;
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::folders::{
    RepoMountAttachRequest, RepoMountListResponse, RepoMountMoveRequest, RepoMountOrigin,
    RepoMountRequest,
};
use sidekicks_contracts::repo::methods::{
    RepoMountAttach, RepoMountDetach, RepoMountGitInitialize, RepoMountList, RepoMountMove,
    RepoMountRead, RepoMountReattach,
};
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, VcsType};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_workspace::folder::usage::RepoFolderUsage;
use sidekicks_workspace::git::worktree::moved_tree::CheckoutRecovery;

use crate::daemon::process::workspace_services::RepoMountMethods;

/// Registers the folder verbs over `methods`. A detach, whatever it answers, then asks for
/// the worktree cleanup since it can fail after committing. A re-attach or move,
/// whatever it answers, forgets the setup cards of the trees it retired and reads its project into
/// the projects list again. Each refuses as its service refuses. Fails the start when a method is
/// already registered.
pub(crate) fn register_repo_mounts(
    registry: &mut MethodRegistryBuilder,
    methods: RepoMountMethods,
) -> Result<(), RegistrationError> {
    let RepoMountMethods {
        tree_moves,
        workspaces,
        projects,
        mounts,
        health,
        usage,
        reattach,
        setup,
        list_feed,
        cleanup,
    } = methods;
    {
        let usage = Arc::clone(&usage);
        let mounts = Arc::clone(&mounts);
        let health = Arc::clone(&health);
        registry.register::<RepoMountGitInitialize, _>(
            move |request: RepoMountRequest, _context: HandlerContext| {
                let usage = Arc::clone(&usage);
                let mounts = Arc::clone(&mounts);
                let health = Arc::clone(&health);
                async move {
                    health.initialize_git(request.repo_mount_id).await?;
                    Ok(usage.read_mount(&mounts, &request.repo_mount_id).await?)
                }
                .boxed()
            },
        )?;
    }
    let attaching = Arc::clone(&projects);
    let attached_health = Arc::clone(&health);
    registry.register::<RepoMountAttach, _>(
        move |request: RepoMountAttachRequest, _context: HandlerContext| {
            let projects = Arc::clone(&attaching);
            let health = Arc::clone(&attached_health);
            async move {
                let mut mount = projects.attach_or_find(&request).await?.mount;
                if mount.vcs_type == VcsType::None
                    && health
                        .detect_git(
                            mount.repo_mount_id,
                            Path::new(mount.canonical_root.as_str()),
                        )
                        .await?
                {
                    mount.vcs_type = VcsType::Git;
                }
                Ok(mount)
            }
            .boxed()
        },
    )?;
    let listing_mounts = Arc::clone(&mounts);
    let reading = Arc::clone(&usage);
    registry.register::<RepoMountRead, _>(
        move |request: RepoMountRequest, _context: HandlerContext| {
            let usage = Arc::clone(&reading);
            let mounts = Arc::clone(&mounts);
            let health = Arc::clone(&health);
            async move {
                let mount = usage.read_mount(&mounts, &request.repo_mount_id).await?;
                if mount.state == RepoMountState::Attached
                    && mount.vcs_type == VcsType::None
                    && health
                        .detect_git(mount.id, Path::new(mount.canonical_root.as_str()))
                        .await?
                {
                    return Ok(usage.read_mount(&mounts, &request.repo_mount_id).await?);
                }
                Ok(mount)
            }
            .boxed()
        },
    )?;
    let listing = Arc::clone(&usage);
    registry.register::<RepoMountList, _>(
        move |_request: EmptyPayload, _context: HandlerContext| {
            let usage = Arc::clone(&listing);
            let mounts = Arc::clone(&listing_mounts);
            async move {
                Ok(RepoMountListResponse {
                    mounts: usage.list(&mounts).await?,
                })
            }
            .boxed()
        },
    )?;
    let detaching = Arc::clone(&tree_moves);
    let detach_workspaces = Arc::clone(&workspaces);
    registry.register::<RepoMountDetach, _>(
        move |request: RepoMountRequest, _context: HandlerContext| {
            let projects = Arc::clone(&projects);
            let cleanup = cleanup.clone();
            let tree_moves = Arc::clone(&detaching);
            let workspaces = Arc::clone(&detach_workspaces);
            async move {
                let repo_mount_id = request.repo_mount_id;
                tree_moves
                    .resume_issued(&workspaces, CheckoutRecovery::NativeDetach(repo_mount_id))
                    .await?;
                // The request names no actor and no correlation, so the detach records none.
                let detached = projects.detach(repo_mount_id, None, None).await;
                cleanup.request();
                Ok(detached?)
            }
            .boxed()
        },
    )?;
    {
        let usage = Arc::clone(&usage);
        let reattach = Arc::clone(&reattach);
        let setup = Arc::clone(&setup);
        let list_feed = Arc::clone(&list_feed);
        let tree_moves = Arc::clone(&tree_moves);
        let workspaces = Arc::clone(&workspaces);
        registry.register::<RepoMountReattach, _>(
            move |request: RepoMountRequest, context: HandlerContext| {
                let usage = Arc::clone(&usage);
                let reattach = Arc::clone(&reattach);
                let setup = Arc::clone(&setup);
                let tree_moves = Arc::clone(&tree_moves);
                let workspaces = Arc::clone(&workspaces);
                let list_feed = Arc::clone(&list_feed);
                async move {
                    // Read first: the re-attach moves the project onto a new mount without an
                    // event.
                    let project_id =
                        read_project_of(&usage, &request.repo_mount_id, &context).await?;
                    tree_moves
                        .resume_issued(&workspaces, CheckoutRecovery::Mount(request.repo_mount_id))
                        .await?;
                    let reattached = reattach.reattach(&request, &context.cancellation).await;
                    setup.forget_retired().await;
                    if let Some(project_id) = project_id {
                        list_feed.refresh(&[project_id]);
                    }
                    Ok(reattached?)
                }
                .boxed()
            },
        )?;
    }
    registry.register::<RepoMountMove, _>(
        move |request: RepoMountMoveRequest, context: HandlerContext| {
            let usage = Arc::clone(&usage);
            let reattach = Arc::clone(&reattach);
            let setup = Arc::clone(&setup);
            let tree_moves = Arc::clone(&tree_moves);
            let workspaces = Arc::clone(&workspaces);
            let list_feed = Arc::clone(&list_feed);
            async move {
                // Read first: the move puts the project on a new mount and folder without an event.
                let project_id = read_project_of(&usage, &request.repo_mount_id, &context).await?;
                tree_moves
                    .resume_issued(&workspaces, CheckoutRecovery::Mount(request.repo_mount_id))
                    .await?;
                let moved = reattach
                    .move_to_folder(&request, &context.cancellation)
                    .await;
                setup.forget_retired().await;
                if let Some(project_id) = project_id {
                    list_feed.refresh(&[project_id]);
                }
                Ok(moved?)
            }
            .boxed()
        },
    )
}

// The project a mount serves, `None` for a chat's own workspace or a worktree's folder.
async fn read_project_of(
    usage: &RepoFolderUsage,
    repo_mount_id: &RepoMountId,
    context: &HandlerContext,
) -> Result<Option<ProjectId>, HandlerError> {
    let origin = context
        .cancellation
        .run_until_cancelled(usage.read_origin(repo_mount_id))
        .await
        .ok_or(HandlerError::Canceled)??;
    Ok(match origin {
        RepoMountOrigin::Attached { project_id, .. } => Some(project_id),
        RepoMountOrigin::Managed { .. } | RepoMountOrigin::Worktree { .. } => None,
    })
}
