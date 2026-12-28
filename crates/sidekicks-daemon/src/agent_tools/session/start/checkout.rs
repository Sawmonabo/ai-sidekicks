//! Keep the selected checkout through initial delivery, including after reconnect.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::session::directory::SessionWorkingFolderUpdateRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::start::StartSettings;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_provider::driver::callback_tool::CallbackToolStanding;
use sidekicks_session::working_folder::SessionWorkingFolderError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::{SessionEventAppendError, SessionEventEmitError};
use sidekicks_workspace::execution_root::ExecutionRootError;
use sidekicks_workspace::git::worktree::creation::{
    CreateWorktreeInput, NameCollision, WorktreeCreationError, WorktreeNameRequest,
};
use sidekicks_workspace::git::worktree::occupancy::read_standing_in_repository;
use sidekicks_workspace::git::worktree::reads::{
    read_current_branch, read_listed_worktrees, tree_name_of,
};
use sidekicks_workspace::project::records::{AttachedProjectRoot, read_project_root_on};
use sidekicks_workspace::service::WorkspaceServiceError;

use super::super::send::send_error;
use super::{AgentToolError, Authority, SessionToolExecutor, ToolResult, project_of, tool_error};
use crate::orchestration::session_messages::send::{checkout_changed, require_checkout};

impl SessionToolExecutor {
    /// Inspect the owner's current checkout and any local checkout to inherit.
    pub(in crate::agent_tools::session) async fn selected_checkout(
        &self,
        session: SessionId,
        inherit: Option<SessionId>,
        fork_tree: Option<WorktreeId>,
    ) -> ToolResult<Option<(AttachedProjectRoot, PathBuf, Option<PathBuf>)>> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                let Some(project) = project_of(reader, session)? else {
                    return Ok::<_, AgentToolError>(None);
                };
                let Some(root) = read_project_root_on(reader, &project)?
                    .filter(|repo| repo.vcs_type == VcsType::Git)
                else {
                    return Ok(None);
                };
                // Creation binds a checkout before any run has an execution root.
                let standing = read_standing_in_repository(reader, root.repo_mount_id)?;
                let selected = |id| {
                    standing
                        .iter()
                        .rev()
                        .find(|workspace| workspace.session_id == id && !workspace.is_run_owned)
                };
                let current = selected(session);
                if fork_tree.is_some() && current.and_then(|row| row.worktree_id) != fork_tree {
                    return Err(send_error(checkout_changed()));
                }
                let current =
                    current.map_or_else(|| root.canonical_root.clone(), |row| row.folder.clone());
                let inherited = inherit.and_then(selected).map(|row| row.folder.clone());
                Ok(Some((root, current, inherited)))
            })
            .await
    }
    /// Select the first prompt's working folder using the normal folder and worktree operations.
    pub(super) async fn bind_folder(
        &self,
        authority: &Authority<'_>,
        session: SessionId,
        request: &StartSettings,
        fork_tree: Option<WorktreeId>,
        inherit: Option<SessionId>,
    ) -> ToolResult<(Option<String>, Option<SessionWorkingFolderUpdateRequest>)> {
        let checkout = self.selected_checkout(session, inherit, fork_tree).await?;
        let branch = request.branch.as_ref().map(FreeFormText::as_str);
        let worktree = request.worktree.as_ref().map(FreeFormText::as_str);
        let Some((repo, current, parent)) = checkout else {
            if fork_tree.is_some() {
                return Err(send_error(checkout_changed()));
            }
            if branch.is_some() || worktree.is_some() {
                return Err(AgentToolError::Refused(
                    "Choose a project with a Git repository.".into(),
                ));
            }
            return Ok((None, None));
        };
        let git = &self.actions.forks.git;
        let place = repo.place.as_ref();
        let inherited = parent.unwrap_or_else(|| current.clone());
        // A project fork already checked out its fresh branch at the copied conversation.
        let forked = fork_tree.is_some();
        let (chosen, selected_branch) = if branch == Some("new") && !forked {
            let base = read_current_branch(git, place, &inherited)
                .await
                .map_err(AgentToolError::failed)?
                .map(GitRefName::new)
                .transpose()
                .map_err(AgentToolError::failed)?;
            let name = match worktree {
                Some(name) => name.to_owned(),
                None => self
                    .actions
                    .forks
                    .creator
                    .fork_name(
                        &repo.repo_mount_id,
                        &session,
                        request
                            .branch_seed
                            .as_ref()
                            .map_or("", FreeFormText::as_str),
                    )
                    .await
                    .map_err(AgentToolError::failed)?
                    .as_str()
                    .to_owned(),
            };
            self.make_tree(
                authority,
                session,
                repo.repo_mount_id,
                WorktreeNameRequest::BranchName(name),
                if worktree.is_some() {
                    NameCollision::Refuse
                } else {
                    NameCollision::Suffix
                },
                base,
            )
            .await?
        } else if !forked && (branch.is_some() || worktree.is_some()) {
            let mut found = None;
            for tree in read_listed_worktrees(git, place, &repo.canonical_root, None)
                .await
                .map_err(AgentToolError::failed)?
            {
                if tree.is_bare
                    || tree.is_prunable
                    || !tree.is_path_exact
                    || branch.is_some_and(|name| tree.branch_name.as_deref() != Some(name))
                {
                    continue;
                }
                if let Some(name) = worktree
                    && tree_name_of(&tree.path)
                        .map_err(AgentToolError::failed)?
                        .as_str()
                        != name
                {
                    continue;
                }
                if found.replace((tree.path, tree.branch_name)).is_some() {
                    return Err(AgentToolError::Refused(
                        "Choose one worktree by its branch.".into(),
                    ));
                }
            }
            match (found, branch, worktree) {
                (Some(selection), _, _) => selection,
                (None, Some(branch), None) => {
                    let name =
                        GitRefName::new(branch.to_owned()).map_err(AgentToolError::failed)?;
                    self.make_tree(
                        authority,
                        session,
                        repo.repo_mount_id,
                        WorktreeNameRequest::ExistingBranch(name),
                        NameCollision::Refuse,
                        None,
                    )
                    .await?
                }
                _ => {
                    return Err(AgentToolError::Refused(
                        "No worktree matches that name and branch.".into(),
                    ));
                }
            }
        } else {
            let selected = read_current_branch(git, place, &inherited)
                .await
                .map_err(AgentToolError::failed)?;
            (inherited, selected)
        };
        let update = SessionWorkingFolderUpdateRequest {
            session_id: session,
            path: FilesystemPath::new(chosen.to_string_lossy().into_owned())
                .map_err(AgentToolError::failed)?,
        };
        if current != chosen {
            let folders = Arc::clone(&self.actions.folders);
            let request = update.clone();
            let messages = Arc::clone(&self.actions.messages);
            let result = authority
                .settle_action(move |cancel| async move {
                    let _delivery = messages.deliveries.acquire(session).await;
                    folders
                        .set(&request, Some(cancel))
                        .await
                        .map_err(folder_error)
                })
                .await?;
            require_checkout(result.disposition).map_err(send_error)?;
        }
        Ok((selected_branch, Some(update)))
    }

    async fn make_tree(
        &self,
        authority: &Authority<'_>,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        name: WorktreeNameRequest,
        on_collision: NameCollision,
        base_ref: Option<GitRefName>,
    ) -> ToolResult<(PathBuf, Option<String>)> {
        let creator = Arc::clone(&self.actions.forks.creator);
        authority
            .settle_action(move |cancel| async move {
                creator
                    .create(CreateWorktreeInput {
                        cancel_before_queue: Some(cancel),
                        worktree_id: WorktreeId::try_from(mint_uuid_v7())
                            .expect("a minted worktree id"),
                        repo_mount_id,
                        session_id,
                        run_id: None,
                        name,
                        on_collision,
                        base_ref,
                        carry_uncommitted_from: None,
                        actor: None,
                        correlation_id: None,
                    })
                    .await
                    .map(|tree| (tree.fs_root, Some(tree.branch_name.as_str().to_owned())))
                    .map_err(|error| {
                        if let WorktreeCreationError::Record(record) = &error
                            && canceled(record)
                        {
                            AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())
                        } else {
                            AgentToolError::Refused(error.to_string())
                        }
                    })
            })
            .await
    }
}

fn canceled(error: &SessionEventEmitError) -> bool {
    matches!(
        error,
        SessionEventEmitError::Append(SessionEventAppendError::Append(EventAppendError::Canceled))
    )
}

fn folder_error(error: SessionWorkingFolderError) -> AgentToolError {
    let denied = match &error {
        SessionWorkingFolderError::Append(event) => canceled(event),
        SessionWorkingFolderError::Root(root) => matches!(
            root.as_ref(),
            ExecutionRootError::Workspace(WorkspaceServiceError::Append(event)) if canceled(event)
        ),
        SessionWorkingFolderError::Refused(_)
        | SessionWorkingFolderError::Read(_)
        | SessionWorkingFolderError::Row(_)
        | SessionWorkingFolderError::Folder(_)
        | SessionWorkingFolderError::Branch(_)
        | SessionWorkingFolderError::Write(_)
        | SessionWorkingFolderError::Sweep(_) => false,
    };
    if denied {
        AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())
    } else {
        tool_error(error)
    }
}
