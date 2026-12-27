//! Starts, adopts or resumes a conversation on the account's service, then binds its routes.
//! A failed resume never becomes a new conversation.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Map;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolHost;
use sidekicks_provider::driver::SessionSpawnContextResolver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, DriverResumeResult, ProviderSessionHandle, ResumeSessionParams,
};
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::tool_server_route::{ToolServerOpening, ToolServerRoute};
use sidekicks_provider::process_identity::ProviderProcessIds as _;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_provider::spawned_version::to_binding_version_carriers;
use sidekicks_provider::usage_delta_accountant::{ThreadBaseEstablishment, UsageAxisCounts};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::port_registration::PortRegistration;

use self::resumed_thread::ResumeKind;
use crate::agent_list::CodexCallbackTools;
use crate::app_server_protocol::{THREAD_RESUME_METHOD, THREAD_START_METHOD};
use crate::auth_status::classify_codex_resume_recovery_condition;
use crate::commands::CodexProviderCommandCache;
use crate::compaction::bound::CodexCompactionRequest;
use crate::delivery::frames::CodexFrameDelivery;
use crate::exec_relay::selection::{check_owner, confirm_environment};
use crate::exec_relay::session_environments::{SessionEnvironment, hold_codex_session_environment};
use crate::hooks::tools::CodexHookTools;
use crate::notification_routing::{CodexRoutedFrames, CodexSessionRouting};
use crate::output_speed::read_codex_declared_tier;
use crate::permission_level::{CodexProfileFolders, CodexProfileId};
use crate::run::routes::CodexRunRoutes;
use crate::service::home::CodexConversationHome;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::service::threads::ThreadClaim;
use crate::session::context_reading::CodexContextStart;
use crate::session::errors::{CodexError, read_codex_failure_words};
use crate::session::establishment::adoption::CodexRestoredHelper;
use crate::session::establishment::answer_steer::CodexAnswerSteer;
use crate::session::establishment::mcp_read::{
    CallTable, CodexCall, CodexServerRead, compose_codex_call_table, send_with_stale_name_resend,
};
use crate::session::establishment::settings::{
    CodexProfileRefresh, CodexSettingsRequest, compose_resume_settings_request,
    read_codex_personal_permissions, require_execution_posture,
};
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::history::CodexListedTurn;
use crate::session::inbound::{
    CodexSessionInboundReceiver, CodexSessionInboundSender, codex_session_inbound,
};
use crate::session::level_fallback::{CodexProfileFallback, read_codex_profile_fallback};
use crate::session::owed_turn_ends::{end_owed_codex_helper_turn, end_owed_codex_turns};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::{CodexEstablishedConversation, CodexSessionRecord};
use crate::thread::settings::tool_servers::recovery::live_route;
use crate::thread::settings::tool_servers::{
    ChangedToolRoute, CodexDaemonToolServers, CodexToolHost,
};
use crate::thread::settings::{
    CodexThreadSettings, compose_codex_thread_start_params, set_codex_project_config,
};
use crate::thread::view::{CodexThreadStatus, read_started_model, read_thread};

pub(crate) mod adoption;
pub(crate) mod answer_steer;
pub(crate) mod continuation;
mod fork;
pub(crate) mod helpers;
mod kept_writers;
pub(crate) mod mcp_read;
mod resume;
pub(super) mod resumed_thread;
pub(crate) mod settings;

/// What the establishment reads and composes through, shared by every session of the driver.
pub(crate) struct CodexSessionEstablishmentDependencies {
    /// The continuation owner receives late provider echoes even during the resume hold.
    pub(crate) continue_given_back: Arc<
        PortRegistration<Arc<dyn sidekicks_provider::driver::ports::ContinueGivenBackListener>>,
    >,
    /// The transition queue for this driver, distinct for each independent agent.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// The same fork scheduler used by live turns when a continuation changes level.
    pub(crate) config_forks: Arc<CodexConfigForks>,
    /// The fixed configuration of an agent working apart from the session's lead.
    pub(crate) agent:
        Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentRunSettings>>,
    /// The services, one per credential home.
    pub(crate) services: Arc<CodexServiceRegistry>,
    /// Where each session runs, resolved at every start and resume.
    pub(crate) spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    /// Resolves each posture's curated credential list.
    pub(crate) execution_postures: Arc<ExecutionPostureService>,
    /// The current login environment.
    pub(crate) base_environment: sidekicks_platforms::LoginEnvironment,
    /// The names no environment row may set.
    pub(crate) reserved_names: Arc<ReservedEnvironmentNames>,
    /// The folder the helpers' role files are written under, one folder per session.
    pub(crate) helper_roles_folder: PathBuf,
    /// The route to the daemon's tool servers, once its owner registered it.
    pub(crate) tool_server_route: Arc<PortRegistration<Arc<dyn ToolServerRoute>>>,
    /// The callback-tool host each spawn installs its own registry on, beside the route.
    pub(crate) callback_tool_host: Arc<PortRegistration<Arc<CallbackToolHost>>>,
    /// Answers the calls each spawn's hook rows make on its hooks entry.
    pub(crate) hook_tools: Arc<CodexHookTools>,
    /// The frame delivery, which the frames that waited for a conversation go to.
    pub(crate) delivery: Arc<CodexFrameDelivery>,
    /// The driver's run routes, which an adopted conversation's live turns are bound on again.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// The provider command lists, whose list read before a resume is dropped.
    pub(crate) provider_commands: Arc<CodexProviderCommandCache>,
    /// Which provider process runs each session, where each session's service process is kept.
    pub(crate) processes: Arc<ProviderProcessRegistry>,
    /// The approval pipeline's reviewer blocks, whose held presses a retired binding lets go.
    pub(crate) reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
}

/// A conversation established and not yet open: its record and queue, the claim that holds its
/// frames, how its usage is based once its routing band binds it, and, for an adopted one, its
/// turns as Codex listed them and the helpers it holds again.
pub(crate) struct CodexEstablishedSession {
    enrollment: tokio::sync::OwnedRwLockReadGuard<()>,
    // A canceled opening owns its subscriptions through the last routing wait.
    reservation: adoption::registration::Reservation,
    record: CodexSessionRecord,
    receiver: CodexSessionInboundReceiver,
    claim: ThreadClaim,
    // Kept from the conversation's metadata exactly when it was resumed.
    context_start: CodexContextStart,
    // Oldest first; none for a fresh conversation.
    listed_turns: Vec<CodexListedTurn>,
    helpers: Vec<CodexRestoredHelper>,
    // The steer of the person's answers a held lead's running continuation is owed once the
    // session's task runs; none for a fresh conversation.
    answer_steer: Option<CodexAnswerSteer>,
}

/// A conversation open on its service: what its session's task holds, and the frames binding it
/// released, which the task applies first.
pub(crate) struct CodexOpenedSession {
    /// The record.
    pub(crate) record: CodexSessionRecord,
    /// The queue the task drains.
    pub(crate) receiver: CodexSessionInboundReceiver,
    /// The routing band, bound to the conversation.
    pub(crate) routing: CodexSessionRouting,
    /// The frames that waited for the conversation, delivered.
    pub(crate) routed: CodexRoutedFrames,
    /// Where the conversation's context reading starts from.
    pub(crate) context_start: CodexContextStart,
}

/// What a resume by a session's handle did: the result to answer, and the session to open once it
/// resumed.
pub(crate) struct CodexHandleResume {
    /// The result.
    pub(crate) result: DriverResumeResult,
    /// The session, `None` when the resume failed.
    pub(crate) established: Option<Box<CodexEstablishedSession>>,
}

impl CodexHandleResume {
    // The caller can act on a local refusal. A resume report otherwise carries
    // the recovery condition and only the provider's own words as its detail.
    async fn failed(
        service: Option<&CodexService>,
        error: CodexError,
    ) -> Result<Self, DriverError> {
        if let CodexError::Driver(driver) = &error
            && driver.recovery_action().is_some()
        {
            return Err(error.into());
        }
        Ok(Self {
            result: compose_failed_resume(service, &error).await,
            established: None,
        })
    }
}

/// A resume in place's result, and whether it failed because its service went down under it.
pub(crate) struct CodexInPlaceOutcome {
    /// An explicit rejoin was refused before native resume. Keep the live binding.
    pub(crate) kept_refusal: Option<DriverError>,
    /// Delivery must wait for the session worker to return to its queue.
    pub(crate) answer_steer: Option<CodexAnswerSteer>,
    /// The result.
    pub(crate) result: DriverResumeResult,
    /// Whether the resume failed because its service went down under it: the service held no
    /// connection, or its connection closed before the answer. The service's next recovery
    /// resumes the conversation again; any other failure is the live service's refusal.
    pub(crate) is_service_lost: bool,
}

/// A conversation resumed in place, its turns as Codex listed them, none when it failed, and the
/// frames rebinding it released, which the session's task applies.
pub(crate) struct CodexInPlaceResume {
    /// The result, and why it failed where it did.
    pub(crate) outcome: CodexInPlaceOutcome,
    /// The exact dial that delivered the successful resume.
    pub(crate) connection: Option<Arc<crate::transport::connection::CodexAppServerConnection>>,
    /// The conversation's turns, oldest first.
    pub(crate) listed_turns: Vec<CodexListedTurn>,
    /// How Codex read the conversation at the resume, `None` when it failed.
    pub(crate) status: Option<CodexThreadStatus>,
    /// The frames that waited for the conversation, delivered.
    pub(crate) routed: CodexRoutedFrames,
}

/// Starts, reopens and resumes the conversations of the driver's sessions; the caller holds each
/// session's slot. The service stays up whatever a leg does to its own conversation.
pub(crate) struct CodexSessionEstablishment {
    dependencies: CodexSessionEstablishmentDependencies,
}

impl CodexSessionRecord {
    /// A changed switch requires a fresh listing on the conversation's existing routes.
    pub(crate) fn needs_browser_reopen(&self) -> bool {
        self.daemon_tool_servers
            .as_ref()
            .and_then(|servers| servers.route().browser.as_deref())
            .is_some_and(
                sidekicks_provider::port::tool_server_route::BrowserToolSwitch::needs_reopen,
            )
    }

    /// Reloads this idle conversation under the session's slot. Returns false when the
    /// unloaded conversation needs a new tool route and must move to a checked fork.
    pub(crate) async fn reopen_browser_tools(
        &mut self,
        services: &CodexServiceRegistry,
    ) -> Result<bool, CodexError> {
        let switch = self
            .daemon_tool_servers
            .as_ref()
            .and_then(|servers| servers.route().browser.clone())
            .expect("only a conversation with browser tools can owe a reopen");
        let connection = self.service.connection()?;
        let call = CodexCall::new(&self.service, &self.provider_account_id, &connection)?;
        let settings = self.fresh_thread_settings(services, call, None).await?;
        // Leave an active goal loaded so the person can still pause it. The
        // resume checks again once Codex has actually released the conversation.
        let _payer = call.hold()?;
        crate::goals::check_goal_before_resume(&connection, &self.thread_id).await?;
        call.check()?;
        check_owner(&self.service, &self.inbound, &self.thread_id, &settings)?;
        let started = tokio::time::Instant::now();
        let _claim = self.service.begin_thread_claim();
        switch.begin_reopen();
        super::slots::request_unsubscribe(&connection, &self.thread_id).await?;
        let deadline = started + crate::service::supervisor::CODEX_UNLOAD_TIMEOUT;
        if !self.service.await_unloaded(&self.thread_id, deadline).await {
            return Err(CodexError::Transport {
                detail: "Codex did not release the conversation to reload browser tools."
                    .to_owned(),
                cause: None,
            });
        }
        let resumed = CodexSessionEstablishment::request_resume_with_settings(
            services,
            self,
            &settings,
            &self.service,
            &connection,
            self.daemon_tool_servers.as_ref(),
            ResumeKind::Reopen,
        )
        .await;
        if matches!(&resumed, Err(CodexError::Transport { cause: Some(error), .. })
            if error.is::<ChangedToolRoute>())
        {
            self.is_config_fork_owed = true;
            return Ok(false);
        }
        let resumed = resumed?;
        let thread = read_thread(&resumed.reply, THREAD_RESUME_METHOD)?;
        self.daybreak = crate::daybreak::Daybreak::read(
            &self.service,
            &self.provider_account_id,
            &connection,
            &thread,
            &settings.working_directory,
        )
        .await;
        self.thread_settings = settings;
        self.thread_settings.hook_admission = None;
        self.thread_settings.applied_effort = self
            .settle_opening_settings(call, &resumed.reply, None)
            .await?;
        self.has_daemon_hook_rows = resumed.hooks.has_daemon;
        self.realtime_model = resumed.realtime_model;
        self.note_resumed_profile(resumed.fallback, true);
        switch.finish_reopen();
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis(),
            "Codex reopened the conversation for browser tools"
        );
        Ok(true)
    }

    // A loaded thread can report its old profile. Keep it visible until the fork, without
    // storing it as a new choice that could widen the session's requested level.
    fn note_resumed_profile(&mut self, fallback: Option<CodexProfileFallback>, was_loaded: bool) {
        let stale = was_loaded && fallback.is_some();
        self.note_running_profile(fallback);
        if stale {
            self.is_config_fork_owed = true;
            self.is_fallback_level_owed = false;
        }
    }
}

impl CodexProfileFolders {
    /// Refreshes the denies and extra writable folders and draws fresh names before a resume
    /// or fork. A failed read leaves the previous profiles intact.
    pub(crate) async fn refresh_permissions(
        &mut self,
        services: &CodexServiceRegistry,
        account: &ProviderAccountId,
        guest: Option<&Arc<sidekicks_provider::wsl::GuestHome>>,
        compaction: Option<CodexCompactionRequest<'_>>,
    ) -> Result<CodexProfileRefresh, CodexError> {
        let profile_id = CodexProfileId::new()?;
        let permissions = read_codex_personal_permissions(
            services,
            account,
            guest,
            &self.working_directory,
            compaction,
        )
        .await?;
        self.git = settings::read_git_paths(
            &self.working_directory,
            self.git.as_ref().map(|git| git.common_folder.as_path()),
            guest.map(Arc::as_ref),
        )
        .await?;
        self.personal_denies = permissions.denies;
        self.additional_writable_folders = permissions.writable_roots;
        self.profile_id = profile_id;
        Ok(permissions.refreshed)
    }
}

impl CodexSessionEstablishment {
    /// The establishment over `dependencies`.
    pub(crate) fn new(dependencies: CodexSessionEstablishmentDependencies) -> Self {
        Self { dependencies }
    }

    fn inbound(
        &self,
        session: SessionId,
    ) -> (CodexSessionInboundSender, CodexSessionInboundReceiver) {
        let (mut sender, receiver) = codex_session_inbound(session);
        if self.dependencies.agent.is_some() {
            sender.agent_slots = Some(Arc::downgrade(&self.dependencies.slots));
        }
        (sender, receiver)
    }

    /// Starts a conversation on the account's service and returns its handle and session.
    /// A failure to read the profile, confirm required hooks or obtain the version releases it.
    pub(crate) async fn create(
        &self,
        params: &CreateSessionParams,
    ) -> Result<(ProviderSessionHandle, CodexEstablishedSession), CodexError> {
        // Composed before the service is touched, so an unresolvable context costs nothing.
        let selected = (!params.use_provider_model).then_some(params);
        let composed = self
            .compose_thread_settings(CodexSettingsRequest {
                session_id: params.session_id,
                model: params.model.as_str(),
                larger_window: selected.and_then(|choice| choice.larger_window),
                auto_compact_percent: selected.and_then(|choice| choice.auto_compact_percent),
                fixed_start_tokens: None,
                effort: params.effort.as_ref(),
                execution_posture: params.execution_posture.as_ref(),
                agent_settings: params.agent_settings.as_ref(),
                subagent_policy: params.subagent_policy.as_ref(),
                tool_servers: params.tool_servers.as_deref(),
                provider_account_id: &params.provider_account_id,
            })
            .await?;
        let mut settings = composed.thread_settings;
        let execution_posture = require_execution_posture(params.execution_posture.as_ref())?;
        let home = CodexConversationHome::for_pin(params.account_pin);
        let service = self
            .start_service(&params.provider_account_id, home, composed.guest)
            .await?;
        let enrollment = self
            .dependencies
            .services
            .enroll(&service, params.session_id)?;
        // A switch with no session to move left the switching service where it was, so the new
        // session's account is handed to it here, before its conversation starts.
        if matches!(home, CodexConversationHome::Switching) {
            service
                .dependencies()
                .switching
                .carry_for_session(&service, &params.provider_account_id)
                .await?;
        }
        service.check_takes_new_work(THREAD_START_METHOD)?;
        let connection = service.connection()?;
        let call = CodexCall::new(&service, &params.provider_account_id, &connection)?;
        self.prepare_launch(&mut settings, params.session_id, call)
            .await?;
        // Held until the conversation is established, so a start that fails retires it.
        let environment = hold_codex_session_environment(
            &service,
            &connection,
            SessionEnvironment::conversation(params.session_id, settings.agent.as_deref()),
        )
        .await?;
        let claim = service.begin_thread_start_claim(params.session_id);
        // Opened once, so a start sent again carries the same secret.
        let tool_servers = self
            .open_tool_servers(
                &service,
                params.session_id,
                params.agent_id,
                CodexCallbackTools::new(
                    params.callback_tools.as_deref(),
                    &params.agent_pack,
                    settings.subagent_policy.as_ref(),
                    settings.agent_settings.as_ref(),
                    params.on_mcp_server_status.clone(),
                ),
                ToolServerOpening::New,
            )
            .await?;
        crate::hooks::agents::prepare(
            &mut settings,
            &service,
            params.session_id,
            &params.provider_account_id,
            tool_servers.as_ref(),
        )
        .await?;
        let servers = tool_servers.as_ref();
        let services = &*self.dependencies.services;
        let (start_settings, start_connection, start_environment, start_claim) = (
            &settings,
            &*connection,
            environment.environment_id.as_str(),
            &claim,
        );
        let start_service = &service;
        let (reply, hooks, compaction, deferred_speed, realtime_model, _payer) =
            send_with_stale_name_resend(
                start_connection,
                &settings.working_directory,
                CodexServerRead::Session,
                move |mut loaded| async move {
                    call.check()?;
                    let (compaction, service_tier) = start_settings
                        .start_options(params, start_service, start_connection, &loaded)
                        .await?;
                    let (table, hooks) = compose_codex_call_table(
                        services,
                        call,
                        start_settings,
                        servers,
                        &mut loaded,
                        CallTable::NewThread { retained: false },
                    )
                    .await?;
                    let mut start = compose_codex_thread_start_params(
                        start_settings,
                        selected.map(|choice| choice.model.as_str()),
                        compaction.token_limit,
                        table,
                        start_environment,
                        &loaded,
                    );
                    set_codex_project_config(
                        &mut start.config,
                        &start_settings.working_directory,
                        true,
                        &loaded,
                        start_settings.level,
                    )
                    .await;
                    hooks.apply(&mut start.config);
                    let deferred_speed = params
                        .output_speed
                        .as_ref()
                        .filter(|_| service_tier.is_none());
                    start.service_tier = service_tier;
                    // This persistent preference grants no program access.
                    start.daybreak_enabled =
                        Some(crate::daybreak::initial_choice(&params.row_values));
                    // The servers' read answered first, after every warning of `initialize`.
                    start_claim
                        .send_start(async {
                            let payer = call.hold()?;
                            let reply = start_connection
                                .request_guarded_start(
                                    THREAD_START_METHOD,
                                    &start,
                                    &hooks.guards(&[]),
                                )
                                .await?;
                            Ok((
                                reply,
                                hooks,
                                compaction,
                                deferred_speed,
                                loaded.realtime_model,
                                payer,
                            ))
                        })
                        .await
                },
            )
            .await?;
        let thread = read_thread(&reply, THREAD_START_METHOD)?;
        settings.compaction = compaction;
        let (inbound, receiver) = self.inbound(params.session_id);
        let mut record = CodexSessionRecord::new(CodexEstablishedConversation {
            session_id: params.session_id,
            lead_agent_id: params.agent_id,
            service: Arc::clone(&service),
            inbound,
            thread_id: thread.id.clone(),
            // Named by the session's first run.
            binding_id: None,
            provider_account_id: params.provider_account_id.clone(),
            turn_boundaries: Vec::new(),
            thread_settings: settings,
            execution_posture,
            // Every turn names its mode, so the first carries the one the session stores.
            session_mode: params.mode,
            output_speed_request: params
                .output_speed
                .as_ref()
                .map(|level| level.as_str().to_owned()),
            declared_output_speed: read_codex_declared_tier(params.session_id, &reply),
            thread_paths: service.personal_thread_paths(&reply),
            on_mcp_server_status: params.on_mcp_server_status.clone(),
            daemon_tool_servers: tool_servers,
        });
        record.has_daemon_hook_rows = hooks.has_daemon;
        record.realtime_model = realtime_model;
        // Queue account moves immediately. Binding and usage reads can outlast
        // the next switch, and the queue opens only once those reads finish.
        let reservation = adoption::registration::Reservation::new(
            &record,
            &connection,
            &self.dependencies.hook_tools,
            adoption::registration::Opening::Adopt(std::slice::from_ref(&thread.id)),
        )?;
        let prepared = async {
            record.daybreak = crate::daybreak::Daybreak::read(
                &service,
                &params.provider_account_id,
                &connection,
                &thread,
                &record.thread_settings.working_directory,
            )
            .await;
            let settings = &mut record.thread_settings;
            confirm_environment(
                &connection,
                &thread.id,
                &environment.environment_id,
                &settings.working_directory,
            )
            .await?;
            check_owner(&service, &record.inbound, &thread.id, settings)?;
            let resolved_model = if params.use_provider_model {
                Some(
                    settings
                        .settle_started_model(&service, read_started_model(&reply)?)
                        .await,
                )
            } else {
                None
            };
            let fallback =
                read_codex_profile_fallback(&connection, &reply, &record.thread_settings).await?;
            hooks.confirm(&connection, &thread.id, &reply).await?;
            record.thread_settings.applied_effort = record
                .settle_opening_settings(call, &reply, deferred_speed)
                .await?;
            let version = service
                .version_reading()
                .ok_or_else(|| CodexError::Transport {
                    detail: "The Codex service reported no version for the new session's binding."
                        .to_owned(),
                    cause: None,
                })?;
            call.check()?;
            if let Some(opened) = &mut record.daemon_tool_servers {
                opened.accept(false)?;
            }
            Ok::<_, CodexError>((fallback, version, resolved_model))
        }
        .await;
        let (fallback, version, resolved_model) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                reservation.rollback().await;
                return Err(error);
            }
        };
        record.note_running_profile(fallback);
        environment.keep();
        // `id` is the resume key; `sessionId` groups a thread tree, so the two differ.
        let mut runtime_metadata = Map::new();
        home.keep_in(&mut runtime_metadata);
        live_route(&record, &thread.id, record.daemon_tool_servers.as_ref())
            .apply(&mut runtime_metadata);
        let handle = ProviderSessionHandle {
            resolved_model,
            provider_session_id: thread.session_id,
            resume_handle: thread.id,
            spawned_version: to_binding_version_carriers(&version),
            runtime_metadata,
        };
        Ok((
            handle,
            CodexEstablishedSession {
                enrollment,
                reservation,
                record,
                receiver,
                claim,
                context_start: CodexContextStart::FirstRequest,
                listed_turns: Vec::new(),
                helpers: Vec::new(),
                answer_steer: None,
            },
        ))
    }

    /// The service of the home holding a resting session's stored conversation, started, and the
    /// settings composed from its resume material, awaiting the copy's payer before reading
    /// agent notes. Fails as the composition or the service's start fails.
    pub(crate) async fn compose_resting_conversation(
        &self,
        params: &ResumeSessionParams,
    ) -> Result<
        (
            Arc<CodexService>,
            CodexThreadSettings,
            tokio::sync::OwnedRwLockReadGuard<()>,
        ),
        CodexError,
    > {
        let home =
            CodexConversationHome::checked(&params.runtime_metadata).map_err(CodexError::Driver)?;
        let composed = self
            .compose_thread_settings(compose_resume_settings_request(params))
            .await?;
        let service = self
            .start_service(&params.provider_account_id, home, composed.guest)
            .await?;
        let enrollment = self
            .dependencies
            .services
            .enroll(&service, params.session_id)?;
        Ok((service, composed.thread_settings, enrollment))
    }

    /// Opens an established conversation on its service: its routing band binds it, its usage
    /// based at zero for a fresh one, which leaves `prior_emitted` unread, and at `prior_emitted`
    /// for a resumed one, since the provider's counter survives a resume, and binds again each
    /// helper an adoption holds; the session's queue is attached, the conversation and its helpers
    /// registered and its held frames delivered, and the claim let go; last, each turn an adoption
    /// bound that Codex listed as over, and each restored helper's newest turn listed over, is
    /// ended as Codex ended it.
    pub(crate) async fn open(
        &self,
        established: CodexEstablishedSession,
        prior_emitted: UsageAxisCounts,
        compare: bool,
    ) -> CodexOpenedSession {
        let CodexEstablishedSession {
            enrollment: _enrollment,
            reservation,
            mut record,
            receiver,
            claim,
            context_start,
            listed_turns,
            helpers,
            answer_steer: _,
        } = established;
        record.thread_settings.hook_admission = None;
        let is_resumed = matches!(context_start, CodexContextStart::Kept(_));
        let base = if is_resumed {
            // The list read before the resume is stale; a fresh read follows the next request.
            self.dependencies
                .provider_commands
                .discard_listing(record.session_id);
            ThreadBaseEstablishment::Resume {
                prior_emitted_cumulative: prior_emitted,
            }
        } else {
            ThreadBaseEstablishment::Fresh
        };
        let mut routing = CodexSessionRouting::new();
        // Even a turn completed offline routes its owed end through this hold.
        if compare && record.thread_settings.agent.is_none() {
            routing.resumed_delivery_hold.open_for(&record);
        }
        let thread_id = record.thread_id.clone();
        let delivery = &self.dependencies.delivery;
        let mut routed = routing
            .bind_session_thread(delivery, &mut record, thread_id, base)
            .await;
        for helper in &helpers {
            let restored = routing
                .restore_helper_thread(
                    delivery,
                    &mut record,
                    helper.thread_id.clone(),
                    helper.prior_emitted,
                    helper.model.clone(),
                )
                .await;
            routed.extend(restored);
        }
        drop(claim);
        let ended = end_owed_codex_turns(&mut routing, delivery, &mut record, &listed_turns).await;
        routed.extend(ended);
        for helper in &helpers {
            let ended = end_owed_codex_helper_turn(
                &mut routing,
                delivery,
                &mut record,
                &helper.thread_id,
                &helper.newest_turn,
            )
            .await;
            routed.extend(ended);
        }
        self.record_service_process(record.session_id, &record.service);
        reservation.commit();
        CodexOpenedSession {
            record,
            receiver,
            routing,
            routed,
            context_start,
        }
    }

    /// Takes `session_id` out of the daemon's provider processes, as its record is let go.
    pub(crate) fn let_go_service_process(&self, session_id: SessionId) {
        let processes = &self.dependencies.processes;
        if let Some(identity) = processes.process_identity(&session_id) {
            processes.remove_exited(session_id, identity);
        }
    }

    /// Takes every session on `service` out of the daemon's provider processes once its process
    /// ended.
    pub(crate) fn forget_service_process(&self, service: &CodexService) {
        for inbound in service.attached_sessions() {
            self.let_go_service_process(inbound.session_id());
        }
    }

    // The service of `home`, the switching home or `provider_account_id`'s own, started or joined;
    // one its crash loop left down is started again first, as `session.restart` starts it. Fails as
    // the home's resolve or the start does.
    async fn start_service(
        &self,
        provider_account_id: &ProviderAccountId,
        home: CodexConversationHome,
        guest: Option<Arc<sidekicks_provider::wsl::GuestHome>>,
    ) -> Result<Arc<CodexService>, CodexError> {
        let service = self
            .dependencies
            .services
            .conversation_service(provider_account_id, home, guest)
            .await
            .map_err(CodexError::Driver)?;
        service
            .restart_after_crash_loop(service.dependencies().startup_timeout)
            .await?;
        Ok(service)
    }

    // The daemon's tool servers opened for a new spawn of `session_id` on `service`, installing
    // `callback_tools`.
    async fn open_tool_servers(
        &self,
        service: &Arc<CodexService>,
        session_id: SessionId,
        agent_id: AgentId,
        callback_tools: CodexCallbackTools,
        opening: ToolServerOpening<'_>,
    ) -> Result<Option<CodexDaemonToolServers>, CodexError> {
        CodexDaemonToolServers::open(
            CodexToolHost {
                route: &self.dependencies.tool_server_route,
                host: &self.dependencies.callback_tool_host,
                hooks: &self.dependencies.hook_tools,
            },
            service,
            session_id,
            agent_id,
            callback_tools,
            opening,
        )
        .await
    }

    // A cold load or new fork must not re-admit addresses from a previous daemon.
    async fn reopen_tool_servers(
        &self,
        record: &mut CodexSessionRecord,
        service: &Arc<CodexService>,
    ) -> Result<(), CodexError> {
        let callbacks = record.callback_tools();
        let Some(adopted) = record.daemon_tool_servers.take() else {
            return Ok(());
        };
        adopted.rollback();
        record.daemon_tool_servers = self
            .open_tool_servers(
                service,
                record.session_id,
                record.lead_agent_id,
                callbacks,
                ToolServerOpening::New,
            )
            .await?;
        Ok(())
    }

    // Records `service`'s process as the one running `session_id`, under the identity the
    // service drew when it pinned that process; a service the daemon did not start, which has no
    // process of the daemon's, records none.
    fn record_service_process(&self, session_id: SessionId, service: &CodexService) {
        let Some(identity) = service.process_identity() else {
            self.let_go_service_process(session_id);
            return;
        };
        self.dependencies.processes.record(session_id, identity);
    }
}

impl CodexEstablishedSession {
    /// Takes the steer of the person's answers the adopted conversation owes its lead, which the
    /// caller sends once the session's task runs.
    pub(crate) fn take_answer_steer(&mut self) -> Option<CodexAnswerSteer> {
        self.answer_steer.take()
    }

    /// The helpers an adopted conversation holds again, each with the spend its usage is based on,
    /// which the caller reads before the session opens.
    pub(crate) fn restored_helpers_mut(&mut self) -> &mut [CodexRestoredHelper] {
        &mut self.helpers
    }
}

/// A failed resume's result: the recovery its failure needs, read from the service where one was
/// reached, and its words bounded.
pub(crate) async fn compose_failed_resume(
    service: Option<&CodexService>,
    error: &CodexError,
) -> DriverResumeResult {
    let recovery_condition = match service {
        Some(service) => classify_codex_resume_recovery_condition(service, error).await,
        None => RecoveryCondition::RecoveryNeeded,
    };
    DriverResumeResult::Failed {
        carried_continue: None,
        recovery_condition,
        failure: describe_error(error),
        provider_failure_detail: read_codex_failure_words(error),
    }
}

#[cfg(test)]
mod tests;
