//! A session started from a tool uses the same creation, fork, workspace and delivery
//! services as the local client.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_agent::tools::session::start::{
    LevelOrigin, SessionStartArguments, SessionStartResult,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::project::{ProjectId, ProjectState};
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, VcsType};
use sidekicks_contracts::session::directory::{
    ChatBindingKind, ProjectBindingKind, SessionChatBinding, SessionCreateChatRequest,
    SessionCreateProjectRequest, SessionCreateRequest, SessionForkRequest, SessionForkResponse,
    SessionLead, SessionProjectBinding, SessionWorkingFolderDisposition,
    SessionWorkingFolderUpdateRequest,
};
use sidekicks_contracts::session::event_cursor::{EventCursor, encode_event_cursor};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::restore::SessionRestoreSkipReason;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolSessionLink, CallbackToolStanding, CallbackWrite,
};
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_session::create::fork::SessionForkSettings;
use sidekicks_session::create::session_lead;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::working_folder::SessionWorkingFolderError;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{SessionEventAppendError, SessionEventEmitError};
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::execution_root::ExecutionRootError;
use sidekicks_workspace::git::worktree::creation::{
    CreateWorktreeInput, NameCollision, WorktreeCreationError, WorktreeNameRequest,
};
use sidekicks_workspace::git::worktree::occupancy::read_standing_in_repository;
use sidekicks_workspace::git::worktree::reads::{
    read_current_branch, read_listed_worktrees, tree_name_of,
};
use sidekicks_workspace::project::records::{
    read_project_root_on, read_roots_on, session_project_sql,
};
use sidekicks_workspace::service::WorkspaceServiceError;
use tokio_util::sync::CancellationToken;

use super::read::READ_PAGE_MAX_BYTES;
use super::send::Prompt;
use super::{
    CallerReference, SessionDirectoryListing, SessionToolExecutor, ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;

/// The first prompt keeps the requested checkout through wait registration.
pub(super) struct StartedSession {
    /// The session and branch reported when the prompt is accepted.
    pub(super) result: SessionStartResult,
    /// The chosen checkout, including the one a fresh fork already uses.
    pub(super) checkout: Option<SessionWorkingFolderUpdateRequest>,
    /// The fork receipt when the request keeps the checkout it created.
    pub(super) fork_tree: Option<WorktreeId>,
}

impl SessionToolExecutor {
    /// Start or fork at the caller's level or a stricter one, then hand over the first message.
    pub(in crate::agent_tools) async fn start(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        mut request: SessionStartArguments,
        links: &mut Vec<CallbackToolSessionLink>,
        row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        if let Some(computer) = &request.computer
            && listing
                .entries
                .first()
                .is_none_or(|entry| fold_name(&entry.computer) != fold_name(computer.as_str()))
        {
            return Err(AgentToolError::Refused(format!(
                "No computer named \"{}\".",
                computer.as_str()
            )));
        }
        let files = self
            .message_files(call, request.files.take().unwrap_or_default())
            .await?;
        let key = ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted client id");
        let mut origin = LevelOrigin::Yours;
        let (id, fork_tree) = if let Some(reference) = &request.from_session {
            let source = listing.resolve(call, reference, CallerReference::AnySession)?;
            let session_id = source.hosted_id()?;
            if let Some(project) = request.project.as_ref()
                && source
                    .project
                    .as_ref()
                    .is_none_or(|name| fold_name(name) != fold_name(project.as_str()))
            {
                return Err(AgentToolError::Refused(
                    "A conversation copy stays in its original project.".into(),
                ));
            }
            let lead = if request.provider.is_some()
                || request.model.is_some()
                || request.effort.is_some()
            {
                Some(self.lead(call, listing, &request, Some(source)).await?)
            } else {
                None
            };
            let anchor_cursor = self.last_message(session_id).await?;
            let level = super::acting_level(call)?;
            let copied = self
                .actions
                .forks
                .fork(
                    SessionForkRequest {
                        session_id,
                        anchor_cursor,
                        name: request.name.take(),
                        client_idempotency_key: key,
                    },
                    Some(SessionForkSettings {
                        caller_level: level,
                        lead,
                    }),
                )
                .await
                .map_err(tool_error)?;
            let (id, tree) = copy_for_prompt(copied, row)?;
            if self.stored_level(id).await? != level {
                origin = LevelOrigin::CopiedSession {
                    name: source.label(),
                };
            }
            links.push(CallbackToolSessionLink {
                source_session_id: id,
                target_session_id: session_id,
                kind: SessionLinkKind::CopiedFrom,
            });
            // Keep the fork's tree unless the caller expressly chooses another checkout.
            let tree = tree.filter(|_| {
                request.worktree.is_none()
                    && request
                        .branch
                        .as_ref()
                        .is_none_or(|branch| branch.as_str() == "new")
            });
            (id, tree)
        } else {
            let project = self.project(call, &request).await?;
            let lead = self.lead(call, listing, &request, None).await?;
            let level = super::acting_level(call)?;
            let create = if let Some(project_id) = project {
                SessionCreateRequest::Project(SessionCreateProjectRequest {
                    client_idempotency_key: key,
                    binding: SessionProjectBinding {
                        kind: ProjectBindingKind::Value,
                        project_id,
                        execution_mode: ExecutionMode::BoundRoot,
                    },
                    lead,
                    use_provider_model: None,
                    permission_level: Some(level),
                    session_mode: None,
                    group_id: None,
                })
            } else {
                if request.group.is_some() || request.branch.is_some() || request.worktree.is_some()
                {
                    return Err(AgentToolError::Refused(
                        "Choose a project for this session.".into(),
                    ));
                }
                SessionCreateRequest::Chat(SessionCreateChatRequest {
                    client_idempotency_key: key,
                    binding: SessionChatBinding {
                        kind: ChatBindingKind::Value,
                    },
                    lead,
                    use_provider_model: None,
                    permission_level: Some(level),
                    session_mode: None,
                    group_id: None,
                })
            };
            let id = self
                .actions
                .forks
                .creation
                .create(create, None)
                .await
                .map_err(tool_error)?
                .session_id;
            if let Some(name) = request.name.take() {
                self.rename_session(call, id, name).await?;
            }
            (id, None)
        };
        let (branch, checkout) = self.bind_folder(call, id, &request, fork_tree).await?;
        if let Some(group) = request.group {
            self.file_session(call, id, group).await?;
        }
        let updated = self
            .directory
            .read_entries()
            .await
            .map_err(AgentToolError::failed)?;
        let target = updated
            .entries
            .iter()
            .find(|entry| entry.id == id.to_string() && !entry.origin.is_typed_in_terminal())
            .ok_or_else(|| AgentToolError::Refused("The new session was deleted.".to_owned()))?;
        let result = SessionStartResult {
            name: target.label(),
            id: id.to_string(),
            provider: self
                .providers
                .descriptor(&target.provider)
                .map_err(tool_error)?
                .name
                .to_owned(),
            model: target.model.clone().unwrap_or_default(),
            project: target.project.clone().unwrap_or_else(|| "Chat".to_owned()),
            branch,
            level: self.stored_level(id).await?,
            level_origin: origin,
        };
        self.prompt(
            call,
            listing,
            target,
            Prompt {
                body: request.message.into_string(),
                files,
                wait: request.wait.unwrap_or(false),
                started: Some(StartedSession {
                    result,
                    checkout,
                    fork_tree,
                }),
            },
            links,
        )
        .await
    }

    async fn last_message(&self, session: SessionId) -> ToolResult<EventCursor> {
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                let sequence: Option<i64> = reader.query_row(
                    "SELECT MAX(sent.sequence) FROM session_events AS sent
                 LEFT JOIN runs ON runs.run_id=sent.run_id WHERE sent.session_id=?1
                 AND sent.sequence<?2 AND sent.type IN (?3,?4) AND runs.parent_run_id IS NULL",
                    rusqlite::params![
                        session.to_string(),
                        bound,
                        SessionEventType::UserMessageSent.as_str(),
                        SessionEventType::AgentMessageSent.as_str()
                    ],
                    |row| row.get(0),
                )?;
                let sequence = sequence.ok_or_else(|| {
                    AgentToolError::Refused("The session has no conversation to copy yet.".into())
                })?;
                encode_event_cursor(sequence).map_err(AgentToolError::failed)
            })
            .await
    }

    async fn project(
        &self,
        call: &CallbackToolInvocation,
        request: &SessionStartArguments,
    ) -> ToolResult<Option<ProjectId>> {
        let session = call.session_id;
        let folder = call
            .terminal
            .as_ref()
            .map(|terminal| (terminal.folder.clone(), terminal.place.clone()));
        let requested = request
            .project
            .as_ref()
            .map(|name| fold_name(name.as_str()));
        self.pool
            .read(ReadLength::Short, move |reader| {
                if requested.is_none() {
                    if let Some((folder, place)) = folder {
                        let mut matches = read_roots_on(reader, None)?.into_iter().filter(|root| {
                            root.canonical_root == folder
                                && sidekicks_workspace::wsl::distribution_place(root.place.as_ref())
                                    == place.as_ref()
                        });
                        let first = matches.next();
                        if matches.next().is_some() {
                            return Err(AgentToolError::Refused(
                                "Choose a project by name.".into(),
                            ));
                        }
                        return Ok(first.map(|root| root.project_id));
                    }
                    return project_of(reader, session);
                }
                let mut query = reader.prepare("SELECT id,name FROM projects WHERE state=?1")?;
                let mut found = None;
                let rows =
                    query.query_map([<&'static str>::from(ProjectState::Active)], |row| {
                        Ok((
                            text_column(row, 0, |text| ProjectId::new(&text))?,
                            row.get::<_, String>(1)?,
                        ))
                    })?;
                for row in rows {
                    let (id, name) = row?;
                    if requested
                        .as_ref()
                        .is_none_or(|wanted| *wanted == fold_name(&name))
                        && found.replace(id).is_some()
                    {
                        return Err(AgentToolError::Refused(format!(
                            "More than one project named \"{name}\"."
                        )));
                    }
                }
                if let (Some(name), None) = (requested, found) {
                    return Err(AgentToolError::Refused(format!(
                        "No project named \"{name}\"."
                    )));
                }
                Ok(found)
            })
            .await
    }

    async fn lead(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: &SessionStartArguments,
        source: Option<&super::SessionDirectoryEntry>,
    ) -> ToolResult<SessionLead> {
        let caller = match source {
            Some(source) => source.provider.clone(),
            None => listing.provider(call)?,
        };
        let provider = match &request.provider {
            None => caller.clone(),
            Some(name) => self
                .providers
                .drivers()
                .find_map(|(id, _)| {
                    let descriptor = self.providers.descriptor(id).ok()?;
                    (id.as_str() == name.as_str()
                        || fold_name(descriptor.name) == fold_name(name.as_str()))
                    .then(|| id.clone())
                })
                .ok_or_else(|| {
                    AgentToolError::Refused(format!("No provider named \"{}\".", name.as_str()))
                })?,
        };
        let inherited = if (call.terminal.is_none() || source.is_some()) && provider == caller {
            let session = match source {
                Some(source) => source.hosted_id()?,
                None => call.session_id,
            };
            let bound =
                session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
            self.pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, AgentToolError>(
                        read_session_lead(reader, &session, bound)?
                            .map(|lead| session_lead(&lead.binding)),
                    )
                })
                .await?
        } else {
            None
        };
        if let Some(mut lead) = inherited.clone()
            && request.model.is_none()
        {
            if let Some(effort) = &request.effort {
                lead.effort = Some(effort.clone());
            }
            return Ok(lead);
        }
        let models = self
            .providers
            .lookup(&provider)
            .map_err(tool_error)?
            .list_models(ListModelsParams {
                independent_agent: None,
                session_id: None,
                provider_account_id: None,
            })
            .await
            .map_err(tool_error)?;
        let model_name = request
            .model
            .as_ref()
            .map(FreeFormText::as_str)
            .or_else(|| {
                (provider == caller)
                    .then(|| listing.caller(call)?.model.as_deref())
                    .flatten()
            });
        let selected = match model_name {
            Some(name) => models.iter().find(|model| {
                model.id.as_str() == name || fold_name(model.name.as_str()) == fold_name(name)
            }),
            None => models
                .iter()
                .find(|model| model.is_default)
                .or_else(|| models.first()),
        }
        .ok_or_else(|| AgentToolError::Refused("Choose a model from session_options.".into()))?;
        Ok(SessionLead {
            provider_name: provider,
            model_id: selected.id.clone(),
            effort: request
                .effort
                .clone()
                .or_else(|| inherited.and_then(|lead| lead.effort)),
            output_speed: None,
            options: None,
            larger_window: if selected.larger_window {
                selected.context_window
            } else {
                None
            },
        })
    }

    async fn bind_folder(
        &self,
        call: &CallbackToolInvocation,
        session: SessionId,
        request: &SessionStartArguments,
        fork_tree: Option<WorktreeId>,
    ) -> ToolResult<(Option<String>, Option<SessionWorkingFolderUpdateRequest>)> {
        let caller = call.session_id;
        let inherit =
            request.from_session.is_none() && request.project.is_none() && call.terminal.is_none();
        let checkout = self
            .pool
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
                    return Err(checkout_changed(session));
                }
                let current =
                    current.map_or_else(|| root.canonical_root.clone(), |row| row.folder.clone());
                let inherited = if inherit {
                    selected(caller).map(|row| row.folder.clone())
                } else {
                    None
                };
                Ok(Some((root, current, inherited)))
            })
            .await?;
        let branch = request.branch.as_ref().map(FreeFormText::as_str);
        let worktree = request.worktree.as_ref().map(FreeFormText::as_str);
        let Some((repo, current, parent)) = checkout else {
            if fork_tree.is_some() {
                return Err(checkout_changed(session));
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
                    .fork_name(&repo.repo_mount_id, &session, request.message.as_str())
                    .await
                    .map_err(AgentToolError::failed)?
                    .as_str()
                    .to_owned(),
            };
            self.make_tree(
                call,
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
                        call,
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
            let result = settle_placement(call, move |cancel| async move {
                folders
                    .set(&request, Some(cancel))
                    .await
                    .map_err(folder_error)
            })
            .await?;
            require_checkout(session, result.disposition)?;
        }
        Ok((selected_branch, Some(update)))
    }

    async fn make_tree(
        &self,
        call: &CallbackToolInvocation,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        name: WorktreeNameRequest,
        on_collision: NameCollision,
        base_ref: Option<GitRefName>,
    ) -> ToolResult<(PathBuf, Option<String>)> {
        let creator = Arc::clone(&self.actions.forks.creator);
        settle_placement(call, move |cancel| async move {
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
                .map_err(|error| match error {
                    WorktreeCreationError::Record(ref record) if canceled(record) => {
                        AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())
                    }
                    other => AgentToolError::Refused(other.to_string()),
                })
        })
        .await
    }
}

// Only this placement survives a lost waiter. The store still refuses its first write
// on caller loss, including a terminal call with no hosted standing. Once admitted,
// the task owns the reservation through completion or cleanup, never the next step.
async fn settle_placement<T, F>(
    call: &CallbackToolInvocation,
    submit: impl FnOnce(AppendCancellation) -> F + Send + 'static,
) -> ToolResult<T>
where
    T: Send + 'static,
    F: Future<Output = ToolResult<T>> + Send + 'static,
{
    super::acting_level(call)?;
    let abandoned = CancellationToken::new();
    let _caller = abandoned.clone().drop_guard();
    let standing = call.standing.clone().map(|standing| {
        let abandoned = abandoned.clone();
        standing.requiring(move || !abandoned.is_cancelled())
    });
    let session = call.session_id;
    tokio::spawn(async move {
        let result = CallbackWrite::Action
            .submit(standing.as_ref(), |cancel| {
                submit(cancel.unwrap_or_else(|| abandoned.clone().into()))
            })
            .await;
        if abandoned.is_cancelled()
            && let Err(error @ (AgentToolError::Failed(_) | AgentToolError::Refused(_))) = &result
        {
            tracing::error!(
                session_id = %session,
                error = error as &(dyn std::error::Error + 'static),
                "session placement failed after its caller disconnected"
            );
        }
        result
    })
    .await
    .map_err(AgentToolError::failed)?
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

/// A move that has not taken effect must leave the new session without its first prompt.
pub(super) fn require_checkout(
    session: SessionId,
    disposition: SessionWorkingFolderDisposition,
) -> ToolResult<()> {
    match disposition {
        SessionWorkingFolderDisposition::Applied => Ok(()),
        SessionWorkingFolderDisposition::Pending => Err(AgentToolError::Refused(format!(
            "Session {session} created · First message not sent\nThe folder change is still pending"
        ))),
        SessionWorkingFolderDisposition::Dropped => Err(checkout_changed(session)),
    }
}

fn checkout_changed(session: SessionId) -> AgentToolError {
    AgentToolError::Refused(format!(
        "Session {session} created · First message not sent\nThe selected folder or branch changed"
    ))
}

// The fork already exists. Leave it at its original checkout for inspection
// before changing folders, sending the first prompt or registering a wait.
fn copy_for_prompt(
    copy: SessionForkResponse,
    row: Option<&mut SessionToolUpdatedPayload>,
) -> ToolResult<(SessionId, Option<WorktreeId>)> {
    const RESULT: &str = "Fork created · First message not sent";
    let (session_id, worktree_id, files, failure) = match copy {
        SessionForkResponse::Chat { session_id } => return Ok((session_id, None)),
        SessionForkResponse::Project {
            session_id,
            worktree_id,
            files,
            failure,
        } => (session_id, worktree_id, files, failure),
    };
    let skipped = files.map(|files| files.skipped).unwrap_or_default();
    if failure.is_none() && skipped.is_empty() {
        return Ok((session_id, Some(worktree_id)));
    }
    let mut report = format!("{RESULT} · {session_id}\n");
    let body_limit = READ_PAGE_MAX_BYTES - report.len();
    let mut body = String::new();
    let mut counts = BTreeMap::new();
    for file in skipped {
        let reason = match file.reason {
            SessionRestoreSkipReason::SymbolicLink => "symbolic link",
            SessionRestoreSkipReason::HardLink => "hard link",
            SessionRestoreSkipReason::NotARegularFile => "not a regular file",
            SessionRestoreSkipReason::DirectoryMoved => "folder moved",
            SessionRestoreSkipReason::TooLarge => "too large to keep",
            SessionRestoreSkipReason::NoPlaceOnVolume => {
                "no storage location outside the checkout on this volume"
            }
            SessionRestoreSkipReason::BranchMovedByCommand => "a Git command moved the branch",
            SessionRestoreSkipReason::AlsoChanged => "also changed by another session",
            SessionRestoreSkipReason::ChangedSinceCapture => {
                "changed since capture or couldn’t be verified"
            }
            SessionRestoreSkipReason::Unmerged => "unresolved merge conflict",
        };
        *counts.entry(reason).or_insert(0_usize) += 1;
        if body.len() <= body_limit {
            writeln!(body, "Skipped {:?} · {reason}", file.path.as_str())
                .expect("writing to a string cannot fail");
        }
    }
    // Preserve every cause when the individual names would crowd out the failure.
    let failure = failure.as_ref().map(|error| error.reason.as_str());
    if body.len() + failure.map_or(0, str::len) > body_limit {
        body.clear();
        for (reason, count) in counts {
            writeln!(body, "Skipped {count} · {reason}").expect("writing to a string cannot fail");
        }
    }
    if let Some(reason) = failure {
        let room = body_limit - body.len();
        if reason.len() > room {
            body.push_str(&reason[..reason.floor_char_boundary(room - '…'.len_utf8())]);
            body.push('…');
        } else {
            body.push_str(reason);
        }
    } else {
        body.pop();
    }
    report.push_str(&body);
    if let Some(row) = row {
        row.failed = true;
        row.result = Some(RESULT.to_owned());
        row.body = Some(body);
    }
    Err(AgentToolError::Refused(report))
}

fn project_of(reader: &rusqlite::Connection, session: SessionId) -> ToolResult<Option<ProjectId>> {
    let project: Option<String> = reader.query_row(
        &format!("SELECT {}", session_project_sql("?1")),
        [session.to_string()],
        |row| row.get(0),
    )?;
    project
        .map(|id| ProjectId::new(&id))
        .transpose()
        .map_err(AgentToolError::failed)
}
