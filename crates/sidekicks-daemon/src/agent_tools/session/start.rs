//! A session started from a tool uses the same creation, fork, workspace and delivery
//! services as the local client.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use sidekicks_agent::tools::session::start::{
    LevelOrigin, SessionStartArguments, SessionStartResult,
};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::project::{ProjectId, ProjectName, ProjectState};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::{
    ChatBindingKind, ProjectBindingKind, SessionChatBinding, SessionCreateChatRequest,
    SessionCreateProjectRequest, SessionCreateRequest, SessionForkRequest, SessionForkResponse,
    SessionLead, SessionProjectBinding, SessionWorkingFolderUpdateRequest,
};
use sidekicks_contracts::session::event_cursor::{EventCursor, encode_event_cursor};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::start::StartSettings;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolSessionLink};
use sidekicks_session::agent_tree::read::invocation::read_child_invocation;
use sidekicks_session::create::fork::SessionForkSettings;
use sidekicks_session::create::{SessionModelChoice, session_lead};
use sidekicks_session::messaging::receipts::{self, Destination};
use sidekicks_session::run::agent::{read_session_lead, uses_provider_model};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};
use sidekicks_workspace::git::worktree::naming::suggest_tail_for;
use sidekicks_workspace::project::records::{read_roots_on, session_project_sql};

use super::read::READ_PAGE_MAX_BYTES;
use super::remote::Authority;
use super::send::{Prompt, Submission};
use super::{
    CallerReference, SessionDirectoryEntry, SessionDirectoryListing, SessionToolExecutor,
    ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;
use crate::orchestration::session_messages::send::FirstCheckout;

mod checkout;

/// The first prompt keeps its checkout through delivery admission.
pub(super) struct StartedSession {
    /// The session and branch reported when the prompt is accepted.
    pub(super) result: SessionStartResult,
    /// The owner disambiguates against its listing after creation.
    pub(super) label: String,
    /// The chosen checkout, including the one a fresh fork already uses.
    pub(super) checkout: Option<FirstCheckout>,
}

/// The first prompt retains the exact original result even after a rename.
pub(super) struct Opening {
    pub(super) result: String,
    pub(super) checkout: Option<FirstCheckout>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Checkout {
    request: SessionWorkingFolderUpdateRequest,
    branch: Option<String>,
    fork_tree: Option<WorktreeId>,
}

/// Everything the owner needs before a session has a recipient for its first message.
pub(super) struct Creation<'a> {
    pub(super) key: ClientUuid,
    pub(super) settings: StartSettings,
    pub(super) level: PermissionLevel,
    pub(super) source: Option<&'a SessionDirectoryEntry>,
}

// A reported terminal model or a new selection has no inherited model-specific options.
fn selected_lead(provider: &ProviderId, model_id: ProviderToken) -> SessionLead {
    SessionLead {
        provider_name: provider.clone(),
        model_id,
        effort: None,
        output_speed: None,
        options: None,
        larger_window: None,
    }
}

impl SessionToolExecutor {
    /// Start or fork at the caller's level or a stricter one, then hand over the first message.
    pub(in crate::agent_tools) async fn start(
        &self,
        call: &CallbackToolInvocation,
        mut request: SessionStartArguments,
        links: &mut Vec<CallbackToolSessionLink>,
        row: &mut Option<SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let wait = request.wait.unwrap_or(false);
        let (hold, digest, prior) = match self.submission(call, &request, wait, row).await? {
            Submission::Replay(answer) => return Ok(answer),
            Submission::Submit {
                hold,
                digest,
                prior,
            } => (hold, digest, prior),
        };
        let mut created = prior.as_ref().and_then(|saved| saved.created.clone());
        let mut unaddressed = prior.as_ref().and_then(|saved| saved.target);
        let outcome = async {
            let id = *hold.key();
            let listing = &self
                .directory
                .read_entries()
                .await
                .map_err(AgentToolError::failed)?;
            let messages = &self.actions.messages;
            if prior.is_none()
                && let Some(answer) = self
                    .start_elsewhere(call, listing, &request, id, &digest, row.as_mut())
                    .await?
            {
                return Ok(answer);
            }
            let files = self
                .message_files(call, request.files.take().unwrap_or_default())
                .await?;
            let (started, target, recipient) = if let Some(previous) = prior {
                let (Some(_), Some(session), Some(result)) =
                    (previous.creation_key, previous.target, previous.created)
                else {
                    return Err(AgentToolError::Refused(
                        "This request already belongs to another action.".into(),
                    ));
                };
                let target = listing
                    .entries
                    .iter()
                    .find(|entry| {
                        entry.has_record
                            && !entry.origin.is_typed_in_terminal()
                            && entry.id == session.text().as_str()
                    })
                    .ok_or_else(|| {
                        AgentToolError::Refused("The original session is unavailable.".into())
                    })?;
                let checkout = previous
                    .checkout
                    .as_deref()
                    .map(serde_json::from_str::<Checkout>)
                    .transpose()
                    .map_err(AgentToolError::failed)?
                    .map(|checkout| FirstCheckout {
                        folders: Arc::clone(&self.actions.folders),
                        request: checkout.request,
                        branch: checkout.branch,
                        fork_tree: checkout.fork_tree,
                    });
                let recipient = listing
                    .labels(&super::remote::Reports::default())
                    .label(super::Selected::Local(target).title());
                (Opening { result, checkout }, target.clone(), recipient)
            } else {
                let source = request
                    .from_session
                    .as_ref()
                    .map(|reference| {
                        listing.resolve(&call.session_id, reference, CallerReference::AnySession)
                    })
                    .transpose()?;
                let key = ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted client id");
                let creation = Creation {
                    key: key.clone(),
                    level: super::acting_level(call)?,
                    source,
                    settings: self.start_settings(call, listing, &request).await?,
                };
                messages
                    .writer
                    .write(vec![receipts::claim(
                        id,
                        call.session_id,
                        &digest,
                        Destination::Start(&key),
                    )])
                    .await
                    .map_err(AgentToolError::failed)?;
                let prepared = self
                    .create_start(
                        &Authority::Tool(call),
                        creation,
                        row.as_mut(),
                        &mut unaddressed,
                    )
                    .await;
                let (started, target) = prepared.inspect_err(|_| {
                    // A fork with skipped files already returned a full creation report.
                    if !row.as_ref().is_some_and(|row| row.failed) {
                        created = unaddressed.map(|session| {
                            format!("Session {session} created · First message not sent")
                        });
                    }
                })?;
                let result = started.result.to_string();
                created = Some(result.clone());
                let checkout = started
                    .checkout
                    .as_ref()
                    .map(|checkout| {
                        serde_json::to_string(&Checkout {
                            request: checkout.request.clone(),
                            branch: checkout.branch.clone(),
                            fork_tree: checkout.fork_tree,
                        })
                    })
                    .transpose()
                    .map_err(AgentToolError::failed)?;
                messages
                    .writer
                    .write(vec![receipts::created(
                        id,
                        &key,
                        target.hosted_id()?,
                        &result,
                        checkout.as_deref(),
                    )])
                    .await
                    .map_err(AgentToolError::failed)?;
                (
                    Opening {
                        result,
                        checkout: started.checkout,
                    },
                    target,
                    started.label,
                )
            };
            if let Some(row) = row.as_mut() {
                super::transcript::address(row, recipient.clone());
                unaddressed = None;
            }
            self.prompt(
                call,
                listing,
                &target,
                Prompt {
                    recipient,
                    hold,
                    digest,
                    body: request.message.into_string(),
                    files,
                    wait,
                    started: Some(started),
                },
                links,
            )
            .await
        }
        .await;
        // The session can commit before a checkout, group or receipt fails.
        // A failed title lookup must never replace the original cause or retry creation.
        if let (Err(_), Some(session), Some(row)) = (&outcome, unaddressed, row.as_mut())
            && let Some(title) = self.created_title(session, &Authority::Tool(call)).await
        {
            super::transcript::address(row, title);
        }
        outcome.map_err(|error| prompt_error(created.as_deref(), error, row.as_mut()))
    }

    /// A committed start can fail before preparation returns its directory entry.
    /// Scope any disambiguating id to the caller, just as on a successful start.
    pub(super) async fn created_title(
        &self,
        session: SessionId,
        authority: &Authority<'_>,
    ) -> Option<String> {
        let entries = self
            .directory
            .read_entries()
            .await
            .map_err(|error| {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not read the new session title"
                );
            })
            .ok()?;
        let target = entries
            .entries
            .iter()
            .find(|entry| entry.has_record && entry.id == session.text().as_str())?;
        Some(
            entries
                .labels(&super::remote::Reports::default())
                .label_with_id(
                    super::Selected::Local(target).title(),
                    &authority.display_id(session).to_string(),
                ),
        )
    }

    /// Resolve model inheritance at the caller. Never export its account, home or checkout.
    pub(super) async fn start_settings(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: &SessionStartArguments,
    ) -> ToolResult<StartSettings> {
        let caller = self.actions.tasks.caller_of(call).await?;
        let caller_provider = caller.provider;
        let inherited = if request.from_session.is_some() {
            None
        } else if call.terminal.is_some() {
            listing
                .caller(call)
                .filter(|entry| entry.provider == caller_provider)
                .and_then(|entry| entry.model.clone())
                .map(ProviderToken::new)
                .transpose()
                .map_err(AgentToolError::failed)?
                .map(|id| selected_lead(&caller_provider, id))
        } else if caller.child {
            let session = call.session_id;
            let run = call.run_id;
            let bound =
                session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
            let binding = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    read_child_invocation(&snapshot, &session, run, bound)
                        .map_err(AgentToolError::failed)?
                        .ok_or_else(|| AgentToolError::Refused("The calling run ended.".into()))
                })
                .await?;
            (binding.provider_name == caller_provider).then(|| {
                let mut lead = selected_lead(&caller_provider, binding.model_id);
                lead.effort = binding.effort;
                lead
            })
        } else {
            let (lead, pending) = self.hosted_lead(call.session_id).await?;
            (!pending && lead.provider_name == caller_provider).then_some(lead)
        };
        let branch_seed = if request
            .branch
            .as_ref()
            .is_some_and(|branch| branch.as_str() == "new")
            && request.worktree.is_none()
        {
            let tail = suggest_tail_for(request.message.as_str());
            (!tail.is_empty())
                .then(|| FreeFormText::new(tail))
                .transpose()
                .map_err(AgentToolError::failed)?
        } else {
            None
        };
        Ok(StartSettings {
            caller_provider,
            inherited,
            branch_seed,
            name: request.name.clone(),
            project: request.project.clone(),
            branch: request.branch.clone(),
            worktree: request.worktree.clone(),
            group: request.group.clone(),
            provider: request.provider.clone(),
            model: request.model.clone(),
            effort: request.effort.clone(),
        })
    }

    // Provisioning can fail after committing the create or fork. Check its own
    // key before returning the failure, without attempting another creation.
    async fn creation_result<T>(
        &self,
        key: ClientUuid,
        result: ToolResult<T>,
        confirmed: &mut Option<SessionId>,
    ) -> ToolResult<T> {
        if result.is_err() {
            match self.actions.forks.creation.read_creation(key).await {
                Ok(record) => *confirmed = record.map(|created| created.session_id),
                Err(error) => tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not verify session creation"
                ),
            }
        }
        result
    }

    /// Both callers use the owner's project, native fork, provider and folder services.
    pub(super) async fn create_start(
        &self,
        authority: &Authority<'_>,
        creation: Creation<'_>,
        row: Option<&mut SessionToolUpdatedPayload>,
        confirmed: &mut Option<SessionId>,
    ) -> ToolResult<(StartedSession, SessionDirectoryEntry)> {
        let Creation {
            key,
            level,
            source,
            settings: mut request,
        } = creation;
        let call = match authority {
            Authority::Tool(call) => Some(*call),
            Authority::Peer { .. } => None,
        };
        let inherit = call
            .filter(|call| source.is_none() && request.project.is_none() && call.terminal.is_none())
            .map(|call| call.session_id);
        let choice = SessionModelChoice {
            model: request.model.take(),
            effort: request.effort.take(),
        };
        let mut origin = LevelOrigin::Yours;
        let (id, fork_tree, preview) = if let Some(source) = source {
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
            let provider = self.start_provider(&request)?;
            let anchor_cursor = self.last_message(session_id).await?;
            authority.check()?;
            let copied = self
                .actions
                .forks
                .fork(
                    SessionForkRequest {
                        session_id,
                        anchor_cursor,
                        name: request.name.take(),
                        client_idempotency_key: key.clone(),
                    },
                    Some(SessionForkSettings {
                        caller_level: level,
                        provider,
                        choice,
                    }),
                )
                .await
                .map_err(tool_error);
            let copied = self.creation_result(key, copied, confirmed).await?;
            let (id, tree) = copy_for_prompt(copied, row, authority, confirmed)?;
            *confirmed = Some(id);
            if self.stored_level(id).await? != level {
                origin = LevelOrigin::CopiedSession {
                    name: source.label().to_owned(),
                };
            }
            // Keep the fork's tree unless the caller expressly chooses another checkout.
            let tree = tree.filter(|_| {
                request.worktree.is_none()
                    && request
                        .branch
                        .as_ref()
                        .is_none_or(|branch| branch.as_str() == "new")
            });
            (id, tree, false)
        } else {
            let project = self.project(call, request.project.as_ref()).await?;
            let provider = self
                .start_provider(&request)?
                .unwrap_or_else(|| request.caller_provider.clone());
            let inherited = request.inherited.take().filter(|lead| {
                lead.provider_name == provider && provider == request.caller_provider
            });
            let selected =
                inherited.or_else(|| choice.model.clone().map(|id| selected_lead(&provider, id)));
            let (mut lead, use_provider_model) = if let Some(lead) = selected {
                (lead, None)
            } else {
                let preview = self
                    .actions
                    .forks
                    .creation
                    .preview_initial_lead(&provider, project, level)
                    .await
                    .map_err(tool_error)?;
                (preview, Some(True::default()))
            };
            choice.apply(&mut lead);
            let create = if let Some(project_id) = project {
                SessionCreateRequest::Project(SessionCreateProjectRequest {
                    client_idempotency_key: key.clone(),
                    binding: SessionProjectBinding {
                        kind: ProjectBindingKind::Value,
                        project_id,
                        execution_mode: ExecutionMode::BoundRoot,
                        request_head: None,
                    },
                    lead,
                    use_provider_model,
                    effort_toggle: None,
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
                    client_idempotency_key: key.clone(),
                    binding: SessionChatBinding {
                        kind: ChatBindingKind::Value,
                    },
                    lead,
                    use_provider_model,
                    effort_toggle: None,
                    permission_level: Some(level),
                    session_mode: None,
                    group_id: None,
                })
            };
            authority.check()?;
            let result = self
                .actions
                .forks
                .creation
                .create(create, None)
                .await
                .map_err(tool_error);
            let id = self
                .creation_result(key, result, confirmed)
                .await?
                .session_id;
            *confirmed = Some(id);
            if let Some(name) = request.name.take() {
                self.rename_session(authority, id, name).await?;
            }
            (id, None, use_provider_model.is_some())
        };
        let (branch, checkout) = self
            .bind_folder(authority, id, &request, fork_tree, inherit)
            .await?;
        if let Some(group) = request.group {
            self.file_session(authority, id, group).await?;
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
        let model = if preview {
            let (lead, pending) = self.hosted_lead(id).await?;
            if pending {
                format!("{} (preview)", lead.model_id.as_str())
            } else {
                lead.model_id.into_string()
            }
        } else {
            target.model.clone().unwrap_or_default()
        };
        let display_id = authority.display_id(id).to_string();
        let result = SessionStartResult {
            name: target.label().to_owned(),
            id: display_id,
            provider: self
                .providers
                .descriptor(&target.provider)
                .map_err(tool_error)?
                .name
                .to_owned(),
            model,
            project: target.project.clone().unwrap_or_else(|| "Chat".to_owned()),
            branch,
            level: self.stored_level(id).await?,
            level_origin: origin,
        };
        let checkout = checkout.map(|request| FirstCheckout {
            folders: Arc::clone(&self.actions.folders),
            request,
            branch: result.branch.clone(),
            fork_tree,
        });
        authority.check()?;
        let label = updated
            .labels(&super::remote::Reports::default())
            .label_with_id(super::Selected::Local(target).title(), &result.id);
        Ok((
            StartedSession {
                result,
                checkout,
                label,
            },
            target.clone(),
        ))
    }

    async fn last_message(&self, session: SessionId) -> ToolResult<EventCursor> {
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                static LAST: LazyLock<String> = LazyLock::new(|| {
                    format!(
                        "SELECT MAX(sent.sequence) FROM session_events AS sent
                     LEFT JOIN runs ON runs.run_id=sent.run_id
                    WHERE sent.session_id=@session AND {} AND sent.type IN (@user,@agent)
                      AND runs.parent_run_id IS NULL",
                        readable_event_sql("sent")
                    )
                });
                let sequence: Option<i64> = reader.query_row(
                    &LAST,
                    rusqlite::named_params! {
                        "@session": session.to_string(),
                        "@read_bound": bound,
                        "@user": SessionEventType::UserMessageSent.as_str(),
                        "@agent": SessionEventType::AgentMessageSent.as_str()
                    },
                    |row| row.get(0),
                )?;
                let sequence = sequence.ok_or_else(|| {
                    AgentToolError::Refused("The session has no conversation to copy yet.".into())
                })?;
                encode_event_cursor(sequence).map_err(AgentToolError::failed)
            })
            .await
    }

    /// A named project resolves here. Only a caller on this computer may inherit a folder.
    pub(super) async fn project(
        &self,
        call: Option<&CallbackToolInvocation>,
        requested: Option<&ProjectName>,
    ) -> ToolResult<Option<ProjectId>> {
        let session = call.map(|call| call.session_id);
        let folder = call
            .and_then(|call| call.terminal.as_ref())
            .map(|terminal| (terminal.folder.clone(), terminal.place.clone()));
        let requested = requested.map(|name| fold_name(name.as_str()));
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
                    return session
                        .map(|id| project_of(reader, id))
                        .transpose()
                        .map(Option::flatten);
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

    fn start_provider(&self, request: &StartSettings) -> ToolResult<Option<ProviderId>> {
        let Some(name) = &request.provider else {
            return Ok(None);
        };
        for (id, _) in self.providers.drivers() {
            let descriptor = self.providers.descriptor(id).map_err(tool_error)?;
            if id.as_str() == name.as_str()
                || fold_name(descriptor.name) == fold_name(name.as_str())
            {
                return Ok(Some(id.clone()));
            }
        }
        Err(AgentToolError::Refused(format!(
            "No provider named \"{}\".",
            name.as_str()
        )))
    }

    // Read the binding and its origin together so a provider preview never becomes a choice.
    async fn hosted_lead(&self, session: SessionId) -> ToolResult<(SessionLead, bool)> {
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let lead = read_session_lead(&snapshot, &session, bound)?
                    .ok_or_else(|| AgentToolError::Refused("The session has no lead.".into()))?;
                let pending = uses_provider_model(&snapshot, &session, &lead.agent_id)?;
                Ok((session_lead(&lead.binding), pending))
            })
            .await
    }
}

/// Once creation succeeded, a failure to send the first prompt must
/// still tell the original caller which session was created.
pub(super) fn prompt_error(
    created: Option<&str>,
    error: AgentToolError,
    row: Option<&mut SessionToolUpdatedPayload>,
) -> AgentToolError {
    let Some(created) = created else { return error };
    // The creation receipt contains an address for the model. Keep it out of
    // the failure displayed below the session title.
    if let Some(row) = row.filter(|row| !row.failed) {
        row.failed = true;
        let reason = match &error {
            AgentToolError::Denied(words) | AgentToolError::Refused(words) => words.as_str(),
            AgentToolError::Failed(_) => "Couldn't confirm the first message",
        };
        super::transcript::record_result(row, &format!("Session created · {reason}"));
    }
    match error {
        AgentToolError::Denied(words) => AgentToolError::Denied(format!("{created}\n{words}")),
        AgentToolError::Refused(words) => AgentToolError::Refused(format!("{created}\n{words}")),
        AgentToolError::Failed(error) => {
            tracing::warn!(
                error = &RedactedError::new(error.as_ref()) as &(dyn Error + 'static),
                "first message admission could not be confirmed"
            );
            AgentToolError::Refused(format!(
                "{created}\nCould not confirm the first message. Check session_list."
            ))
        }
    }
}

// The fork already exists. Leave it at its original checkout for inspection
// before changing folders, sending the first prompt or registering a wait.
fn copy_for_prompt(
    copy: SessionForkResponse,
    row: Option<&mut SessionToolUpdatedPayload>,
    authority: &Authority<'_>,
    confirmed: &mut Option<SessionId>,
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
    if matches!(authority, Authority::Peer { .. }) {
        *confirmed = Some(session_id);
        return Err(AgentToolError::Refused(
            "Check the copied files on the receiving computer.".into(),
        ));
    }
    let mut report = format!("{RESULT} · {session_id}\n");
    let body_limit = READ_PAGE_MAX_BYTES - report.len();
    let mut body = String::new();
    let mut counts = BTreeMap::new();
    for file in skipped {
        let reason = file.reason.label();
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
        *confirmed = Some(session_id);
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
