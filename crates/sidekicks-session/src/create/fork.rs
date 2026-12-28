//! A fork has its own folder, run identities and provider conversation. Its first transaction
//! stores the prefix, binding and outcome under the create key so a retry only finishes binding
//! the workspace, even after the parent was purged.

use std::borrow::Cow;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::{
    SessionForkPreviewRequest, SessionForkPreviewResponse, SessionForkRequest, SessionForkResponse,
};
use sidekicks_contracts::session::events::{
    SessionCreatedParent, SessionCreatedPayload, SessionRenameOrigin,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::contract::settings::resolve_auto_memory;
use sidekicks_provider::driver::session_control::{
    ForkSessionParams, ForkSettlement, ForkedSession, ProviderSessionHandle, PurgeSessionParams,
    ResumeSessionParams, SessionConversation,
};
use sidekicks_provider::run::posture::compose_execution_posture;
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBinding, compose_binding_insert,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::creation::WorktreeCreator;
use sidekicks_workspace::git::worktree::creation::fork::ForkWorktree;

use self::history::History;
use self::source::Source;
use super::lead::agent_binding;
use super::{
    ChatBeingCreated, CreateTarget, SessionCreation, SessionModelChoice, created_prelude,
    session_lead,
};
use crate::changes::renamed_event;
use crate::checkpoints::put_back::{CheckpointFiles, HeldFilePlan, PutBackError};
use crate::checkpoints::restore_cuts::FilesPutBack;
use crate::console_state::auto_memory_change_statement;
use crate::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use crate::related::ranking::SessionRelatedRanking;
use crate::run::agent::SessionLead as StoredLead;
use crate::run::conversation_anchors::ActivePrompts;
use crate::tool_server_switch_offs::inherit_switch_offs;

mod errors;
pub(super) mod history;
mod source;

pub use errors::ForkError;
use errors::refused;

/// Composes the provider's source parameters without opening or moving its process.
pub trait ForkResume: Send + Sync {
    /// Uses the original account and configuration for the provider's own fork.
    fn compose<'a>(
        &'a self,
        session_id: SessionId,
        binding: &'a RuntimeBinding,
        lead: StoredLead,
    ) -> BoxFuture<'a, Result<ResumeSessionParams, DomainError>>;
}

/// A session starting a copy can choose its model and effort, within both sessions' levels.
pub struct SessionForkSettings {
    /// The calling session's own permission level.
    pub caller_level: PermissionLevel,
    /// An explicit provider must agree with the conversation at the chosen message.
    pub provider: Option<ProviderId>,
    /// Only explicit choices override the source that owns the conversation.
    pub choice: SessionModelChoice,
}

/// The creation service and the existing workspace and queue ports a fork needs.
pub struct SessionForks {
    /// The same idempotency lock and provisioning as a new session.
    pub creation: Arc<SessionCreation>,
    /// Grants child manifests for selected parent attachments and verifies transferred bytes.
    pub attachments: Arc<dyn super::transfer::TransferAttachments>,
    /// Refreshes the peers affected by a committed transfer on either computer.
    pub related_ranking: Arc<SessionRelatedRanking>,
    /// The queue's provider session composer.
    pub resume: Arc<dyn ForkResume>,
    /// The session log's readable limits.
    pub read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The checkout operation that makes a fresh linked tree.
    pub creator: Arc<WorktreeCreator>,
    /// The parent's current commit.
    pub git: GitRunner,
    /// Reads from the parent and writes only into the new tree.
    pub files: Arc<CheckpointFiles>,
}

struct Destination {
    session_id: SessionId,
    folder: PathBuf,
    tree: Option<(ForkWorktree, CheckoutSource)>,
}

impl SessionForks {
    /// Reads the turn count and the new worktree's base and file changes without opening a process.
    pub async fn preview(
        &self,
        request: SessionForkPreviewRequest,
    ) -> Result<SessionForkPreviewResponse, ForkError> {
        let source = self.source(request).await?;
        let mut preview = SessionForkPreviewResponse {
            turn_count: source.turn_count,
            base_commit: None,
            working_folder: None,
            worktree_name: None,
            files: None,
        };
        if let Some(project) = &source.project {
            preview.worktree_name = Some(
                self.creator
                    .fork_name(&project.mount_id, &source.session.id, &project.prompt)
                    .await?,
            );
            let head = self.head(&source, project).await?;
            preview.working_folder = Some(FilesystemPath::new(
                project.folder().to_string_lossy().into_owned(),
            )?);
            preview.files = Some(
                self.files
                    .preview_fork(
                        &source.opening,
                        source.next.as_ref(),
                        &head,
                        &project.prompt,
                    )
                    .await,
            );
            preview.base_commit = Some(head);
        }
        Ok(preview)
    }

    /// Makes a fork once per key. A caller going away never strands the copy between steps.
    pub async fn fork(
        self: &Arc<Self>,
        request: SessionForkRequest,
        settings: Option<SessionForkSettings>,
    ) -> Result<SessionForkResponse, ForkError> {
        let service = Arc::clone(self);
        let key = request.client_idempotency_key.clone();
        self.creation
            .key_lock
            .run_held(
                key.clone(),
                async move { Box::pin(service.fork_held(request, settings)).await },
                move |outcome: &Result<SessionForkResponse, ForkError>| {
                    if let Err(error) = outcome {
                        tracing::error!(
                            error = error as &(dyn Error + 'static),
                            key = key.as_str(),
                            "fork failed after the caller disconnected"
                        );
                    }
                },
            )
            .await?
    }

    async fn fork_held(
        &self,
        request: SessionForkRequest,
        settings: Option<SessionForkSettings>,
    ) -> Result<SessionForkResponse, ForkError> {
        let key = request.client_idempotency_key.clone();
        if let Some(recorded) = self.creation.read_recorded(key.clone()).await? {
            let result = self.read_answer(key).await?;
            self.creation.answer_recorded(recorded).await?;
            return Ok(result);
        }
        let mut source = self
            .source(SessionForkPreviewRequest {
                session_id: request.session_id,
                anchor_cursor: request.anchor_cursor.clone(),
            })
            .await?;
        let session_id = SessionId::try_from(mint_uuid_v7()).expect("a minted session id");
        let history = self.history(&source, session_id).await?;
        let caller_level = if let Some(settings) = settings {
            if settings
                .provider
                .as_ref()
                .is_some_and(|provider| provider != &source.binding.provider_name)
            {
                return Err(refused(
                    "A conversation copy stays with its original provider.",
                ));
            }
            let mut lead = session_lead(&source.lead.binding);
            settings.choice.apply(&mut lead);
            let pin = source.lead.binding.provider_account_id.take();
            source.lead.binding = agent_binding(&lead, pin);
            Some(settings.caller_level)
        } else {
            None
        };
        let mut resume = self
            .resume
            .compose(request.session_id, &source.binding, source.lead.clone())
            .await?;
        if let Some(caller_level) = caller_level {
            // The copy must already have the stricter level when its provider first opens it.
            let level = caller_level.min(source.session.permission_level);
            let posture = compose_execution_posture(level, None);
            // An agent copy cannot inherit a suspended choice above its effective ceiling.
            source.requested_level = level;
            resume.execution_posture = Some(posture);
        }
        let _chat = source
            .project
            .is_none()
            .then(|| ChatBeingCreated::enter(&self.creation.chats_being_created, session_id));
        let (destination, mut files) = self.prepare_folder(&source, session_id).await?;
        let has_transcript = history.transcript.is_some();
        let copy = self
            .make_copy(
                &mut source,
                &destination,
                history,
                resume,
                &request,
                &mut files,
            )
            .await;
        // Release an unused plan before cleaning up a failed fork.
        drop(files);
        let result = match copy {
            Ok(result) => result,
            Err(error) => {
                let mut cleanup: Vec<Box<dyn Error + Send + Sync>> = match destination.tree {
                    None => self
                        .creation
                        .managed_workspaces
                        .delete(session_id, source.session.place.as_ref())
                        .await
                        .err()
                        .into_iter()
                        .map(Into::into)
                        .collect(),
                    Some((tree, _)) => self.creator.discard_fork(tree).await,
                };
                if has_transcript
                    && let Err(failure) = super::transfer::transcript::retire(
                        self.files.windows.storage(),
                        &self.creation.reads,
                        &self.creation.writer,
                        session_id,
                        super::transfer::transcript::Retirement::Operation(None),
                    )
                    .await
                {
                    cleanup.push(Box::new(failure));
                }
                return Err(with_cleanup(error, cleanup));
            }
        };
        let recorded = self
            .creation
            .read_recorded(key)
            .await?
            .ok_or_else(|| refused("The new session is no longer available"))?;
        self.creation.answer_recorded(recorded).await?;
        Ok(result)
    }

    async fn read_answer(&self, key: ClientUuid) -> Result<SessionForkResponse, ForkError> {
        self.creation
            .reads
            .read(ReadLength::Short, move |reader| {
                let json: String = reader
                    .prepare_cached(
                        "SELECT fork_result FROM session_create_requests
                          WHERE client_idempotency_key = ?1 AND fork_result IS NOT NULL",
                    )?
                    .query_row([key.as_str()], |row| row.get(0))
                    .optional()?
                    .ok_or_else(|| refused("This request already created another session"))?;
                Ok::<_, ForkError>(serde_json::from_str(&json)?)
            })
            .await
    }

    async fn prepare_folder(
        &self,
        source: &Source,
        session_id: SessionId,
    ) -> Result<(Destination, Option<HeldFilePlan>), ForkError> {
        let Some(project) = &source.project else {
            let chat = self
                .creation
                .managed_workspaces
                .create(session_id, source.session.place.as_ref())
                .await?;
            return Ok((
                Destination {
                    session_id,
                    folder: chat.path,
                    tree: None,
                },
                None,
            ));
        };
        let original = CheckoutSource::project(&self.git, &self.creation.reads, &project.working)
            .await
            .map_err(PutBackError::from)?
            .ok_or(PutBackError::NoCheckout)?;
        let head = self.head(source, project).await?;
        // Select the immutable anchor and checkout rules against one base
        // before checkout hooks, setup or the provider can change files.
        let files = self
            .files
            .hold_fork_plan(&source.opening, source.next.as_ref(), &head)
            .await;
        let tree = self
            .creator
            .prepare_fork(
                session_id,
                project.mount_id,
                self.creator
                    .fork_name(&project.mount_id, &source.session.id, &project.prompt)
                    .await?,
                GitRefName::new(head.as_str().to_owned())?,
                files.fork_paths(),
            )
            .await?;
        Ok((
            Destination {
                session_id,
                folder: tree.folder().to_path_buf(),
                tree: Some((tree, original)),
            },
            Some(files),
        ))
    }

    async fn make_copy(
        &self,
        source: &mut Source,
        destination: &Destination,
        mut history: History,
        resume: ResumeSessionParams,
        request: &SessionForkRequest,
        files: &mut Option<HeldFilePlan>,
    ) -> Result<SessionForkResponse, ForkError> {
        let session_id = destination.session_id;
        let driver = self
            .creation
            .providers
            .lookup(&source.binding.provider_name)?;
        if let Some((tree, original)) = &destination.tree {
            original
                .verify_bound(&self.git, source.session.place.as_ref())
                .await
                .map_err(PutBackError::from)?;
            tree.require_current(&self.git).await?;
        }
        // Recheck the source and its enabled state after folder creation, immediately
        // before the provider side effect. Carry the same guards into the local append.
        let provider = &source.binding.provider_name;
        let auto_memory = {
            let settings = self.creation.enabled_settings(provider).await?;
            self.creation
                .providers
                .check_capability(provider, DriverCapabilityFlag::SessionFork)?;
            resolve_auto_memory(source.auto_memory, &settings.provider_settings, provider)
        };
        if resume.provider_account_id != source.binding.spawn_config.provider_account_id {
            return Err(refused("Session settings changed"));
        }
        history.statements.extend(self.verify_source(source).await?);
        let spawn_config = &mut source.binding.spawn_config;
        spawn_config
            .execution_posture
            .clone_from(&resume.execution_posture);
        spawn_config.output_speed.clone_from(&resume.output_speed);
        spawn_config.is_account_pinned = source.lead.binding.provider_account_id.is_some();
        let ForkedSession {
            handle,
            prompts,
            settlement,
        } = driver
            .fork_session(ForkSessionParams {
                auto_memory,
                session_id,
                source: resume,
                source_version: SpawnedVersionBindingCarriers {
                    cli_version: source.binding.cli_version.clone(),
                    resolved_executable_path: PathBuf::from(
                        &source.binding.resolved_executable_path,
                    ),
                },
                working_folder: destination.folder.clone(),
                target_turn_id: source.turn_id.clone(),
                target_message_id: source.message_id.clone(),
                is_user_message: source.is_user_message,
                name: request.name.as_ref().map(|name| name.as_str().to_owned()),
            })
            .await?;
        let conversation = SessionConversation {
            plan_file_paths: Vec::new(),
            resume_handle: handle.resume_handle.clone(),
            provider_account_id: source.binding.spawn_config.provider_account_id.clone(),
            runtime_metadata: handle.runtime_metadata.clone(),
        };
        // Keep the copied history and the checkout work together until the local write settles.
        let files = files.take();
        let result = Box::pin(async {
            if !prompts.is_empty() {
                let parent = request.session_id;
                let owners = Arc::clone(&source.owners);
                let damaged = Arc::clone(&self.read_damaged_from_sequence);
                let remap = self
                    .creation
                    .reads
                    .read(ReadLength::Long, move |reader| {
                        let snapshot = reader.unchecked_transaction()?;
                        // Admission and turn attribution can follow the selected prompt.
                        let head = SessionEventReads::new(&snapshot, &*damaged)
                            .read_head(&parent)?
                            .ok_or_else(|| refused("The selected message is no longer readable"))?;
                        let active = ActivePrompts::read(&snapshot, parent, head, &owners)?;
                        Ok::<_, ForkError>(active.remap(session_id, &prompts))
                    })
                    .await?;
                history.statements.extend(remap);
            }
            let answer = match &destination.tree {
                None => SessionForkResponse::Chat { session_id },
                Some((tree, _)) => {
                    tree.require_current(&self.git).await?;
                    let (files, failure) = if let Some(files) = files {
                        match self.files.put_back(&source.opening, tree, files).await {
                            FilesPutBack::Restored(files) => (Some(files), None),
                            FilesPutBack::Partial { outcome, failure } => {
                                (Some(outcome), Some(failure))
                            }
                            FilesPutBack::Failed(failure) => (None, Some(failure)),
                        }
                    } else {
                        (None, None)
                    };
                    SessionForkResponse::Project {
                        session_id,
                        worktree_id: tree.id(),
                        files,
                        failure,
                    }
                }
            };
            self.record(source, destination, history, handle, request, &answer)
                .await?;
            Ok(answer)
        })
        .await;
        let cleanup = match settlement {
            ForkSettlement::PurgeOnFailure if result.is_ok() => return result,
            ForkSettlement::PurgeOnFailure => {
                driver
                    .purge_session(PurgeSessionParams {
                        place: source.session.place.clone(),
                        session_id,
                        conversations: vec![conversation],
                    })
                    .await
            }
            ForkSettlement::Staged(settle) => settle(result.is_ok()).await,
        };
        match result {
            Ok(answer) => {
                if let Err(error) = cleanup {
                    tracing::warn!(
                        %session_id,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not retire the copy receipt after recording the fork"
                    );
                }
                Ok(answer)
            }
            Err(error) => Err(with_cleanup(
                error,
                cleanup.err().into_iter().map(Into::into).collect(),
            )),
        }
    }

    async fn record(
        &self,
        source: &Source,
        destination: &Destination,
        history: History,
        handle: ProviderSessionHandle,
        request: &SessionForkRequest,
        answer: &SessionForkResponse,
    ) -> Result<(), ForkError> {
        let session_id = destination.session_id;
        let History {
            mut main_agent,
            lead_run,
            binding_id,
            points,
            mut appends,
            statements,
            transcript,
        } = history;
        // Finish the birth event before inheriting files. Only its draft is needed for the append.
        let first = {
            let binding = &source.lead.binding;
            let lead = session_lead(binding);
            let target = CreateTarget {
                use_provider_model: false,
                effort_toggle: None,
                key: &request.client_idempotency_key,
                lead: &lead,
                permission_level: Some(source.requested_level),
                session_mode: Some(source.session.session_mode),
                shape: source.session.shape,
                project_id: source.project.as_ref().map(|project| project.project_id),
                execution_mode: ExecutionMode::BoundRoot,
                request_head: None,
                group_id: None,
                directory: destination
                    .tree
                    .as_ref()
                    .map(|_| destination.folder.to_string_lossy().into_owned()),
            };
            // Guard the account that owns this conversation. Keep the lead's
            // pin choice separate from the account used for the copy.
            main_agent.binding = binding.clone();
            main_agent.binding.provider_account_id =
                Some(source.binding.spawn_config.provider_account_id.clone());
            main_agent.pending_switch = None;
            let (mut birth, account) = self
                .creation
                .prepare_birth(target, session_id, Some(main_agent))
                .await?;
            birth
                .agent
                .binding
                .provider_account_id
                .clone_from(&binding.provider_account_id);
            birth.place.clone_from(&source.session.place);
            let created_at = WireInstant::now();
            let mut prelude = created_prelude(&birth, &account, &created_at);
            if let Some(enabled) = source.auto_memory {
                prelude.push(auto_memory_change_statement(
                    &session_id,
                    enabled,
                    created_at.as_str(),
                ));
            }
            prelude.push(WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_create_requests SET fork_result = @result \
                     WHERE session_id = @session",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@session", session_id.text().as_str()),
                    text_binding("@result", &serde_json::to_string(answer)?),
                ]),
                expected_row_count: Some(1),
            });
            // The fork exists even if its first prompt fails or the caller loses the reply.
            prelude.push(recorded_session_link_statement(&RecordedSessionLink {
                source_session_id: session_id,
                target_session_id: request.session_id,
                kind: SessionLinkKind::CopiedFrom,
                occurred_at: created_at.as_str().to_owned(),
            }));
            prelude.push(inherit_switch_offs(request.session_id, session_id));
            prelude.extend(statements);
            let (binding_row, _) = compose_binding_insert(CreateRuntimeBindingInput {
                id: binding_id.clone(),
                run_id: lead_run,
                provider_name: source.binding.provider_name.clone(),
                contract_version: source.binding.contract_version.clone(),
                spawned_version: handle.spawned_version,
                resume_handle: Some(handle.resume_handle),
                spawn_config: source.binding.spawn_config.clone(),
                runtime_metadata: handle.runtime_metadata,
            })?;
            prelude.push(binding_row);
            birth.agent.created_at = created_at.clone();
            let created = SessionEvent::SessionCreated(Box::new(SessionCreatedPayload {
                session_id,
                shape: source.session.shape,
                main_agent: Some(birth.agent),
                workflow_definition_id: None,
                parent: Some(SessionCreatedParent {
                    session_id: request.session_id,
                    anchor_cursor: source.anchor.clone(),
                    title: source.title.clone(),
                }),
                scratch_for_definition_id: None,
                actor: None,
                place: birth.place,
            }));
            (
                SessionEventDraft::of_session(session_id, &created)?,
                SessionEventLinkage {
                    transactional_prelude: prelude,
                    occurred_at: Some(created_at),
                    correlation_id: Some(
                        FreeFormText::new(binding_id.as_str().to_owned())
                            .expect("a minted binding id fits"),
                    ),
                    ..SessionEventLinkage::default()
                },
            )
        };
        appends.insert(0, first);
        if let Some(name) = &request.name {
            let rename = renamed_event(
                session_id,
                Some(name.clone()),
                None,
                SessionRenameOrigin::User,
            );
            appends.push((
                SessionEventDraft::of_session(session_id, &rename)?,
                SessionEventLinkage::default(),
            ));
        }
        let append = |mut appends: Vec<(SessionEventDraft, SessionEventLinkage)>| async move {
            let _transcript = if let Some(copy) = transcript {
                Some(
                    copy.prepare(
                        self,
                        session_id,
                        None,
                        true,
                        &mut appends[0].1.transactional_prelude,
                    )
                    .await
                    .map_err(history::attachment_error)?,
                )
            } else {
                None
            };
            self.creation.appender.append_together(appends).await?;
            Ok::<_, ForkError>(())
        };
        let Some((tree, original)) = &destination.tree else {
            append(appends).await?;
            return Ok(());
        };
        let project = source
            .project
            .as_ref()
            .expect("only a project makes a tree");
        tree.require_current(&self.git).await?;
        tree.append_binding(&mut appends)?;
        let kept = self
            .files
            .fork_storage(session_id, Arc::clone(&self.creation.writer))
            .await?;
        let result = async {
            let inherited = self
                .files
                .inherit(
                    request.session_id,
                    &project.working,
                    original,
                    tree,
                    &kept,
                    points,
                )
                .await?;
            appends[0].1.transactional_prelude.extend(inherited);
            tree.require_current(&self.git).await?;
            kept.verify()?;
            append(appends).await?;
            Ok::<_, ForkError>(())
        }
        .await;
        match result {
            Ok(()) => {
                kept.recorded();
                Ok(())
            }
            Err(error) => Err(with_cleanup(
                error,
                kept.discard(&self.files)
                    .await
                    .err()
                    .into_iter()
                    .map(Into::into)
                    .collect(),
            )),
        }
    }
}

fn with_cleanup(
    error: ForkError,
    failures: Vec<Box<dyn std::error::Error + Send + Sync>>,
) -> ForkError {
    if failures.is_empty() {
        error
    } else {
        ForkError::Cleanup(Box::new(CleanupFailures::new(
            error,
            failures,
            "creating a fork",
        )))
    }
}
