//! A session's process brought up and adopted: a create pinned to a new conversation, a resume of
//! one, and a fork at a recorded turn that moves the session onto it. Each holds its slot's claim
//! while it brings the process up, checks the model and level it runs at, carries the output
//! speed and a planning session's Plan onto it, and either installs it as the session's live
//! process, with its stream, routing and task, or ends it; nothing is left half adopted.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use jiff::Timestamp;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::PathRules;
use sidekicks_provider::callback_tools::spawn_binding::CallbackToolSpawnBinding;
use sidekicks_provider::driver::callback_tool::CallbackToolDispatcher;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, DriverResumeResult, ProviderSessionHandle, SessionToolServer,
    SubagentPolicy,
};
use sidekicks_provider::port::tool_server_route::ToolServerConversation;
use sidekicks_provider::run::posture::CredentialPolicyResolveError;
use sidekicks_provider::tool_call_arguments::ToolCallArgumentStore;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{SetOnce, watch};

use self::context::record_claude_resolved_advisor;
use self::errors::ClaudeEstablishmentError;
use self::figures::ClaudeHeldFigures;
use self::resume::ClaudeContinuedTurn;
use self::spawn_sources::ClaudeSpawnSources;
use crate::delivery::commands::{ClaudeCommandChannel, ClaudeSessionChannel};
use crate::delivery::file_tool_writes::ClaudeFileToolWrites;
use crate::delivery::mcp_tasks::restore::ClaudeKeptCallsSource;
use crate::delivery::stream::{ClaudeSessionStream, ClaudeSessionStreams};
use crate::frame_routing::ClaudeFrameRouting;
use crate::goals::file::{ClaudeGoalFile, ClaudeGoalFork, ClaudeProcessGoal};
use crate::handshake_register::ClaudeHandshakeRegister;
use crate::hooks::helper_limit::{ClaudeHelperLimit, ClaudeHelperProcess, answer_admitted_starts};
use crate::inbox::listener::ClaudeSessionInboxes;
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::routes::ClaudeRunRoutes;
use crate::run::start::claude_session_unavailable;
use crate::session::account_servers::ClaudeAccountServerReads;
use crate::session::arrivals::task::{ClaudeSessionTask, ClaudeSessionTaskServices};
use crate::session::arrivals::{
    ClaudeSessionListener, claude_session_arrivals, drain_claude_session_arrivals,
};
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::ignored_settings::ClaudeSettingsWatch;
use crate::session::inspector_reads::ClaudeInspectorReads;
use crate::session::permission_mode::{ClaudePermissionModeRecord, follow_claude_reported_levels};
use crate::session::permissions::{hold_claude_permission_sends, read_claude_session_rules};
use crate::session::slots::{ClaudeSessionSlots, ClaudeSlotClaim};
use crate::session::state::{
    ClaudeHeldCommandChoices, ClaudeLiveSettings, ClaudeRequestedSpawn, ClaudeSessionRoutingBand,
    ClaudeSpawnBinding, ClaudeUsageEstablishment, LiveClaudeSession,
};
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::requested_claude_ultracode;
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::environment::claude_config_folder;
use crate::spawn::launch::bring_up::{
    ClaudeBringUpRequest, ClaudeRunVisibility, ClaudeSessionSpawn, claude_spawn_permission_mode,
    open_claude_tool_servers,
};
use crate::spawn::launch::installed_build::{ClaudeProcessStarts, ClaudeStartedSession};
use crate::spawn::legs::{
    ClaudeCallbackToolRegistry, ClaudeSpawnLegServices, ClaudeSpawnLegsError,
    ClaudeSpawnLegsRequest, bind_claude_callback_tools, build_claude_spawn_binding,
    build_claude_spawn_bound_legs,
};
use crate::spawn::settings::launch_held::ClaudeLaunchHeld;
use crate::spawn::settings::{ClaudePreApprovals, ClaudeSessionAdvisor};

mod checks;
pub(crate) mod context;
mod errors;
pub(crate) mod figures;
mod fork;
pub(crate) mod resume;
pub(crate) mod spawn_sources;

/// What every establishment shares: the build processes start from, the figures held for it, the
/// session's slots and runs, and the pieces a live process is wired through.
pub(crate) struct ClaudeSessionEstablishment {
    /// Every process the driver starts.
    pub(crate) starts: Arc<dyn ClaudeProcessStarts>,
    /// The figures held for the installed build.
    pub(crate) figures: Arc<ClaudeHeldFigures>,
    /// Every session's slot.
    pub(crate) slots: ClaudeSessionSlots,
    /// The runs bound to each session.
    pub(crate) routes: Arc<ClaudeRunRoutes>,
    /// Each live session's stream.
    pub(crate) streams: Arc<ClaudeSessionStreams>,
    /// The messages written and not yet reported taken.
    pub(crate) prompts: Arc<Mutex<ClaudeSentPrompts>>,
    /// Each process's handshake.
    pub(crate) handshakes: Arc<ClaudeHandshakeRegister>,
    /// The routing every session's frames go through.
    pub(crate) routing: Arc<ClaudeFrameRouting>,
    /// Every session's helper limit.
    pub(crate) helpers: Arc<Mutex<ClaudeHelperLimit>>,
    /// What every live process's task shares.
    pub(crate) task_services: Arc<ClaudeSessionTaskServices>,
    /// The daemon's services a spawn reads.
    pub(crate) sources: Arc<ClaudeSpawnSources>,
    /// Each account's read of its connectors and organization servers.
    pub(crate) account_servers: Arc<ClaudeAccountServerReads>,
    /// What each session's processes showed the inspector.
    pub(crate) inspector_reads: Arc<ClaudeInspectorReads>,
}

// The callback tools a spawn binds: its own, rolled back should it fail, or a fork's, shared with
// the process it forks.
enum ClaudeCallbackBinding {
    Own(CallbackToolSpawnBinding),
    Shared(Arc<CallbackToolSpawnBinding>),
}

// Whether the model the process runs, and the effort the lead asked for, are checked against the
// catalog it declared.
enum ClaudeModelCheck {
    Checked { effort: Option<String> },
    Unchecked,
}

// One process brought up for a session and the settings it starts with.
struct ClaudeSessionStart {
    claim: ClaudeSlotClaim,
    agent_id: AgentId,
    provider_session_id: String,
    conversation: ClaudeConversationStart,
    legs: ClaudeSpawnBoundLegs,
    callback_tools: ClaudeCallbackBinding,
    provider_account_id: ProviderAccountId,
    session_mode: SessionMode,
    output_speed: Option<String>,
    establishment: ClaudeUsageEstablishment,
    command_choices: ClaudeHeldCommandChoices,
    spawn_binding: ClaudeSpawnBinding,
    model_check: ClaudeModelCheck,
    ultracode: Option<bool>,
    step_bound: Option<SafeInt<1>>,
    // The binding a resume answers once the process is up; `None` for a create or a fork.
    resumed_binding_id: Option<RuntimeBindingId>,
    requested_spawn: ClaudeRequestedSpawn,
    // The turn a resume's process continues; `None` for any other start.
    continued_turn: Option<ClaudeContinuedTurn>,
    // When the bring-up began, read once before its spawn.
    began_at: Timestamp,
}

/// A resume's result, and whether the resume brought the process it answers up itself.
pub(crate) struct ClaudeResumeAnswer {
    /// The result the driver answers.
    pub(crate) result: DriverResumeResult,
    /// Whether the resume started a process: `false` when it failed or answered the session's
    /// live process.
    pub(crate) has_started_process: bool,
    /// The held lead's turn the session's live process continues and the person's answers it
    /// continues with, which the caller sends before it answers; `None` with nothing to send.
    pub(crate) live_turn_to_continue: Option<(ClaudeContinuedTurn, String)>,
}

/// What a resume or create asks a spawn to start with, beside its legs.
pub(crate) struct ClaudeSpawnRequest {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The session's lead.
    pub(crate) agent_id: AgentId,
    /// The model, as Claude Code takes `--model`.
    pub(crate) model: String,
    /// The level the session runs at.
    pub(crate) execution_posture: Option<ExecutionPosture>,
    /// The callback tools the session offers.
    pub(crate) callback_tools: Option<Vec<SessionCallbackTool>>,
    /// The helpers' policy.
    pub(crate) subagent_policy: Option<SubagentPolicy>,
    /// The tool servers the session reaches.
    pub(crate) tool_servers: Option<Vec<SessionToolServer>>,
    /// The output schema a run's answer fills.
    pub(crate) output_schema: Option<Map<String, Value>>,
    /// Takes the tool servers' live status.
    pub(crate) on_mcp_server_status: Option<McpServerStatusProducer>,
    /// The account the process runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The Settings values the app stored for the provider.
    pub(crate) row_values: ProviderRowValues,
    /// The Ultracode value the agent asked for; `None` keeps Claude Code's own.
    pub(crate) ultracode: Option<bool>,
    /// The lead's effort, checked against the model's levels; `None` checks none.
    pub(crate) effort: Option<String>,
    /// The turn of the run in progress a resume's process continues; `None` for a create and a
    /// resume naming no run in progress.
    pub(crate) continued_turn: Option<ClaudeContinuedTurn>,
    /// The home holding the resumed conversation, where it is not the account's own.
    pub(crate) conversation_home: Option<PathBuf>,
    /// When the bring-up began, read once before its spawn.
    pub(crate) began_at: Timestamp,
}

impl ClaudeSessionEstablishment {
    /// Brings a new conversation up for the session, pinned to an id the daemon mints. Refuses a
    /// larger-window figure, since Claude Code's model id names its window, and a session whose
    /// slot is held; fails as the bring-up or its checks fail, nothing left running.
    pub(crate) async fn create(
        &self,
        params: CreateSessionParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        let session_id = params.session_id;
        if params.larger_window.is_some() {
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::LargerWindowFigureUnsupported,
                session_id,
                None,
            )
            .into());
        }
        let claim = self.slots.claim_create(session_id)?;
        let provider_session_id = mint_uuid_v7().to_string();
        let request = ClaudeSpawnRequest {
            session_id,
            agent_id: params.agent_id,
            model: params.model.as_str().to_owned(),
            execution_posture: params.execution_posture,
            callback_tools: params.callback_tools,
            subagent_policy: params.subagent_policy,
            tool_servers: params.tool_servers,
            output_schema: params.output_schema,
            on_mcp_server_status: params.on_mcp_server_status,
            provider_account_id: params.provider_account_id,
            ultracode: requested_claude_ultracode(&params.options),
            row_values: params.row_values,
            effort: params.effort.map(FreeFormText::into_string),
            continued_turn: None,
            conversation_home: None,
            began_at: Timestamp::now(),
        };
        let output_speed = params.output_speed.map(FreeFormText::into_string);
        let spawned_version = self
            .spawn_on_command_channel(session_id, async |command_channel| {
                let start = self
                    .compose_start(
                        claim,
                        request,
                        command_channel,
                        provider_session_id.clone(),
                        ClaudeConversationStart::New {
                            provider_session_id: provider_session_id.clone(),
                        },
                        (params.mode, output_speed),
                        ClaudeUsageEstablishment::Fresh,
                    )
                    .await?;
                self.bring_up(start).await
            })
            .await?;
        // Claude Code resumes by the conversation's id, so the handle is that id.
        Ok(ProviderSessionHandle {
            resume_handle: provider_session_id.clone(),
            provider_session_id,
            spawned_version,
        })
    }

    // Runs `spawn` on the session's command channel, opened first: one opened for this spawn is
    // closed should the spawn fail, and one the session held from an earlier spawn is kept.
    async fn spawn_on_command_channel<Spawn, Spawned>(
        &self,
        session_id: SessionId,
        spawn: Spawn,
    ) -> Result<Spawned, ClaudeEstablishmentError>
    where
        Spawn: AsyncFnOnce(
            Option<Arc<ClaudeCommandChannel>>,
        ) -> Result<Spawned, ClaudeEstablishmentError>,
    {
        let channels = &self.sources.command_channels;
        let opening = channels
            .open(session_id)
            .await
            .map_err(ClaudeEstablishmentError::CommandChannel)?;
        let spawned = spawn(
            opening
                .as_ref()
                .map(|opening| Arc::clone(opening.channel())),
        )
        .await;
        if spawned.is_err()
            && matches!(opening, Some(ClaudeSessionChannel::Opened(_)))
            && let Err(error) = channels.close(session_id).await
        {
            tracing::error!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "a failed spawn's command channel could not be removed"
            );
        }
        spawned
    }

    // The start of a create or resume: the context resolved, the legs and callback tools bound,
    // and the creation figures read beside the spawn.
    #[expect(
        clippy::too_many_arguments,
        reason = "the claim, the request and each part of the start a create and a resume differ in"
    )]
    async fn compose_start(
        &self,
        claim: ClaudeSlotClaim,
        request: ClaudeSpawnRequest,
        command_channel: Option<Arc<ClaudeCommandChannel>>,
        provider_session_id: String,
        conversation: ClaudeConversationStart,
        (session_mode, output_speed): (SessionMode, Option<String>),
        establishment: ClaudeUsageEstablishment,
    ) -> Result<ClaudeSessionStart, ClaudeEstablishmentError> {
        let sources = &self.sources;
        let context = context::resolve_claude_spawn_context(
            &sources.ports.spawn_contexts,
            &sources.pool,
            request.session_id,
            request.provider_account_id.clone(),
            &request.row_values,
        )
        .await?
        .in_conversation_home(request.conversation_home.as_deref());
        let step_bound = context.step_bound;
        let host = sources.ports.callback_tool_host.require_port()?;
        let session_id = request.session_id;
        let requested_spawn = ClaudeRequestedSpawn {
            callback_tools: request.callback_tools.clone(),
            row_values: request.row_values,
        };
        let provider_account_id = request.provider_account_id;
        let legs = build_claude_spawn_bound_legs(
            ClaudeSpawnLegsRequest {
                session_id,
                model: request.model,
                execution_posture: request.execution_posture,
                subagent_policy: request.subagent_policy,
                tool_servers: request.tool_servers,
                output_schema: request.output_schema,
                on_mcp_server_status: request.on_mcp_server_status,
                command_channel,
                context,
                continues_interrupted_turn: request.continued_turn.is_some(),
                resume_prompt: request
                    .continued_turn
                    .as_ref()
                    .and_then(|turn| turn.prompt.clone()),
            },
            &ClaudeSpawnLegServices::of(sources),
        )
        .await
        .map_err(|error| legs_failure(error, session_id))?;
        let (legs, binding) = bind_claude_callback_tools(
            legs,
            &ClaudeCallbackToolRegistry {
                host,
                is_in_process_route_registered: sources
                    .ports
                    .in_process_tool_servers
                    .port()
                    .is_some(),
            },
            request.callback_tools,
        );
        let spawn_binding = match build_claude_spawn_binding(&legs) {
            Ok(spawn_binding) => spawn_binding,
            Err(refusal) => {
                binding.rollback();
                return Err(refusal.into());
            }
        };
        let command_choices = self
            .figures
            .read_creation_figures(&legs, &provider_account_id);
        Ok(ClaudeSessionStart {
            claim,
            agent_id: request.agent_id,
            provider_session_id,
            conversation,
            legs,
            callback_tools: ClaudeCallbackBinding::Own(binding),
            provider_account_id,
            session_mode,
            output_speed,
            establishment,
            command_choices,
            spawn_binding,
            model_check: ClaudeModelCheck::Checked {
                effort: request.effort,
            },
            ultracode: request.ultracode,
            step_bound,
            resumed_binding_id: None,
            requested_spawn,
            continued_turn: request.continued_turn,
            began_at: request.began_at,
        })
    }

    // Brings the process up and adopts it, answering the build that runs it.
    async fn bring_up(
        &self,
        start: ClaudeSessionStart,
    ) -> Result<SpawnedVersionBindingCarriers, ClaudeEstablishmentError> {
        self.bring_up_and(start, async |_live| Ok(())).await
    }

    // Brings the process up, checks it, runs `before_install` on it, then installs it as the
    // session's live process and starts its task; any failure ends the process and undoes its
    // registry, the claim restores what the slot held, and a session no process runs on any more
    // has its earlier start's settings notices ended.
    async fn bring_up_and<BeforeInstall>(
        &self,
        start: ClaudeSessionStart,
        before_install: BeforeInstall,
    ) -> Result<SpawnedVersionBindingCarriers, ClaudeEstablishmentError>
    where
        BeforeInstall: AsyncFnOnce(&LiveClaudeSession) -> Result<(), ClaudeEstablishmentError>,
    {
        let session_id = start.legs.session_id;
        let brought_up = self.install_brought_up(start, before_install).await;
        if brought_up.is_err() {
            self.task_services
                .ignored_settings
                .end_failed_start(session_id);
        }
        brought_up
    }

    async fn install_brought_up<BeforeInstall>(
        &self,
        start: ClaudeSessionStart,
        before_install: BeforeInstall,
    ) -> Result<SpawnedVersionBindingCarriers, ClaudeEstablishmentError>
    where
        BeforeInstall: AsyncFnOnce(&LiveClaudeSession) -> Result<(), ClaudeEstablishmentError>,
    {
        let ClaudeSessionStart {
            claim,
            agent_id,
            provider_session_id,
            conversation,
            legs,
            callback_tools,
            provider_account_id,
            session_mode,
            output_speed,
            establishment,
            command_choices,
            spawn_binding,
            model_check,
            ultracode,
            step_bound,
            resumed_binding_id,
            requested_spawn,
            continued_turn,
            began_at,
        } = start;
        let session_id = legs.session_id;
        let sources = &self.sources;
        let session_rules =
            match read_claude_session_rules(&sources.ports.session_rules, session_id).await {
                Ok(rules) => rules,
                Err(error) => {
                    callback_tools.roll_back();
                    return Err(ClaudeEstablishmentError::SessionRules(error));
                }
            };
        // A process starts in its level's own mode, so only Plan is named.
        let requested_mode =
            (session_mode == SessionMode::Plan).then_some(ClaudePermissionMode::Plan);
        let permission_mode = Arc::new(ClaudePermissionModeRecord::new(
            claude_spawn_permission_mode(requested_mode, legs.execution_posture.as_ref()),
        ));
        // Subscribed before any frame is read, so a report at start-up is followed once adopted.
        let level_reports = permission_mode.report_changes();
        let (arrivals, receiver) = claude_session_arrivals(session_id);
        let config_folder = claude_config_folder(&legs.spawn_environment, PathRules::NATIVE);
        let kept_calls =
            ClaudeKeptCallsSource::new(config_folder.clone(), provider_session_id.clone());
        // Followed from before the process starts, so every goal outcome it writes is read; a fork
        // passes over the records it copies from its predecessor.
        let fork = if let ClaudeConversationStart::Fork {
            resume_handle,
            resume_at_message_uuid,
            ..
        } = &conversation
        {
            Some(ClaudeGoalFork {
                resume_handle,
                resume_at_message_uuid,
            })
        } else {
            None
        };
        let settings = sources
            .read_settings_sources(&legs.spawn_environment, &legs.working_directory)
            .await
            .map_err(ClaudeEstablishmentError::RepositoryUnreadable)?;
        let (goal_file, restored_goal) = ClaudeGoalFile::open(
            &legs.spawn_environment,
            &provider_session_id,
            fork,
            &settings.sources(),
        )
        .await;
        // A process with no file yet restores none, and a fork keeps what its predecessor held,
        // unless the settings turn hooks off.
        if let Some(restored_goal) = restored_goal {
            self.task_services
                .goal_endings
                .seed(session_id, restored_goal.condition);
        }
        let goal = ClaudeProcessGoal {
            agent_id,
            file: Mutex::new(goal_file),
        };
        let stream = Arc::new(ClaudeSessionStream::new(
            provider_account_id,
            step_bound,
            goal,
            arrivals.clone(),
            Arc::clone(&self.routes),
            Arc::clone(&self.prompts),
            Arc::clone(&permission_mode),
            kept_calls,
            ToolCallArgumentStore::new(&sources.data_folder, session_id),
            ClaudeFileToolWrites::start(Arc::clone(&sources.ports.file_tool_writes)),
        ));
        if let Some(turn) = continued_turn {
            // The resumed process continues the turn itself, with no message to wait on.
            let before = stream.continue_turn(&turn.run, turn.turn_number, turn.provider_turn_id);
            stream.confirm_continued_turn(before);
        }
        if let ClaudeConversationStart::Resume { resume_handle } = &conversation {
            stream.expect_resumed_conversation(resume_handle.clone());
        }
        // The calls the resumed conversation held, rebuilt before its process can end one: its
        // kept files are the resumed conversation's, a fork's predecessor's for a fork.
        if let ClaudeConversationStart::Resume { resume_handle }
        | ClaudeConversationStart::Fork { resume_handle, .. } = &conversation
            && let Err(error) = self
                .task_services
                .delivery
                .rebuild_held_calls(
                    &stream,
                    &sources.ports.held_tool_calls,
                    &ClaudeKeptCallsSource::new(config_folder, resume_handle.clone()),
                )
                .await
        {
            callback_tools.roll_back();
            return Err(ClaudeEstablishmentError::HeldToolCalls(error));
        }
        let mut band = ClaudeSessionRoutingBand::new();
        self.routing
            .bind_session_thread(&mut band, session_id, &provider_session_id, &establishment)
            .await;
        let band = Arc::new(Mutex::new(band));
        let listener = Arc::new(ClaudeSessionListener::new(
            provider_session_id.clone(),
            Arc::clone(&band),
            Arc::clone(&self.routing),
            Arc::clone(&stream),
            arrivals,
        ));
        // Opened before the process starts, since its `initialize` names the servers.
        let tool_servers = match open_claude_tool_servers(
            sources.ports.in_process_tool_servers.port(),
            session_id,
            ToolServerConversation::of_session(session_id),
            callback_tools.dispatcher(),
        ) {
            Ok(tool_servers) => tool_servers,
            Err(error) => {
                callback_tools.roll_back();
                return Err(ClaudeEstablishmentError::ToolServerSecret(error));
            }
        };
        let messaging_socket = self.task_services.inboxes.mint_process_socket(session_id);
        let started = self
            .starts
            .start_session(ClaudeBringUpRequest {
                spawn: ClaudeSessionSpawn {
                    legs: &legs,
                    session_rules: &session_rules,
                    step_bound: step_bound
                        .map(|bound| u32::try_from(bound.get()).unwrap_or(u32::MAX)),
                    in_process_servers: tool_servers.as_ref(),
                    path_rules: PathRules::NATIVE,
                    config_sources: Some(sources.as_ref()),
                },
                provider_session_id: provider_session_id.clone(),
                account: stream.account(),
                conversation,
                listener,
                turn_holds: Some(crate::session::process::ClaudeTurnHolds {
                    routes: Arc::clone(&self.routes),
                    session_id,
                    exports: Arc::clone(&self.task_services.exports),
                }),
                permission_mode: requested_mode,
                messaging_socket: messaging_socket.as_deref(),
                pre_approvals: ClaudePreApprovals::Kept,
                visibility: ClaudeRunVisibility::Seen,
            })
            .await;
        let started = match started {
            Ok(started) => started,
            Err(error) => {
                callback_tools.roll_back();
                if let Some(socket) = &messaging_socket {
                    ClaudeSessionInboxes::remove_process_socket(session_id, socket).await;
                }
                return Err(error.into());
            }
        };
        sources.processes.record(session_id, started.identity);
        self.figures
            .note_build(&started.spawned_version.cli_version.raw_version);
        let checked = self
            .check_started(
                &started,
                &legs,
                agent_id,
                output_speed.as_deref(),
                (model_check, ultracode),
            )
            .await;
        let (applied_output_speed, ultracode_reading) = match checked {
            Ok(applied) => applied,
            Err(error) => {
                self.end_unadopted(
                    &started,
                    session_id,
                    callback_tools,
                    messaging_socket.as_deref(),
                )
                .await;
                return Err(error);
            }
        };
        if let Err(error) = record_claude_resolved_advisor(
            sources.ports.session_advisors.port(),
            session_id,
            &legs.advisor,
            &started.settings_readback.resolved_advisor,
        )
        .await
        {
            self.end_unadopted(
                &started,
                session_id,
                callback_tools,
                messaging_socket.as_deref(),
            )
            .await;
            return Err(ClaudeEstablishmentError::AdvisorRecord(error));
        }
        let live = Arc::new(LiveClaudeSession {
            session_id,
            agent_id,
            provider_session_id: provider_session_id.clone(),
            channel: Arc::clone(&started.channel),
            spawn_binding,
            initialize: started.initialize.clone(),
            command_choices,
            account: stream.account(),
            settings: Mutex::new(ClaudeLiveSettings {
                execution_posture: legs.execution_posture.clone(),
                session_mode,
                // An advisor no one picked is the one Claude Code resolved, which the session then
                // keeps, so a later change to the person's own setting never reaches it.
                advisor: match &legs.advisor {
                    ClaudeSessionAdvisor::Unpicked => {
                        started.settings_readback.resolved_advisor.clone()
                    }
                    picked @ (ClaudeSessionAdvisor::Off | ClaudeSessionAdvisor::Model(_)) => {
                        picked.clone()
                    }
                },
                output_style: legs.output_style.clone(),
                running_model: legs.model.clone(),
                attached_advisor: started.settings_readback.attached_advisor.clone(),
                applied_output_speed,
                ultracode_requested: ultracode,
                ultracode: ultracode_reading.or(started.settings_readback.ultracode),
            }),
            permission_mode,
            process_identity: started.identity,
            callback_tool_binding: callback_tools.into_shared(),
            added_folder_reports: Arc::clone(&self.task_services.added_folder_reports),
            tool_servers,
            process_exit: OnceLock::new(),
            task_ended: SetOnce::new(),
            served_bindings: Mutex::default(),
            messaging_socket,
            mcp_server_readings: Mutex::default(),
            spawned_version: started.spawned_version.clone(),
            resumed_binding_id,
            requested_spawn,
            launch_held: ClaudeLaunchHeld::new(started.launch_held_rules.clone()),
            spawn_bound_legs: legs.without_interrupted_turn(),
        });
        if let Err(error) = before_install(&live).await {
            self.end_unadopted_live(&started, &live).await;
            return Err(error);
        }
        // Bound while the claim still holds the slot, so a close waits for it and releases the
        // inbox after, and a message meanwhile waits for the process instead of waking a closed
        // session.
        self.task_services.inboxes.bind(session_id).await;
        // Taken before the session goes live and kept through the start's report, so a
        // permissions send made once it is live reports its newer reading after this one.
        let turn = hold_claude_permission_sends(session_id).await;
        if let Err(live) = claim.install(Arc::clone(&live)) {
            self.end_unadopted_live(&started, &live).await;
            return Err(ClaudeEstablishmentError::Closed);
        }
        self.task_services
            .idle_sleep
            .note_awake(session_id, &live.channel, began_at);
        self.adopt(&live, stream, band, receiver, level_reports, &started)
            .await;
        self.task_services.ignored_settings.follow(
            ClaudeSettingsWatch::new(
                session_id,
                Arc::clone(&live.channel),
                settings,
                started.executable,
                live.spawn_bound_legs.auto_memory,
            ),
            started.settings_readback.settings_report,
        );
        (live.added_folder_reports)
            .report(session_id, &started.settings_readback.added_folders)
            .await;
        drop(turn);
        self.account_servers
            .read_at_session_start(&live.admitted_provider_account_id());
        // Claude Code's own report of its servers, so the session's list reads from its start.
        let reported = Arc::clone(&live);
        tokio::spawn(async move { reported.read_mcp_status().await });
        Ok(started.spawned_version)
    }

    // The adopted process's stream and task; the helper limit counts the helpers its routing
    // `band` holds beside any copy's, and an interrupt reads there the helpers the session waits
    // on. The follow of Claude Code's own mode moves reads `level_reports`, subscribed at the
    // record's making.
    async fn adopt(
        &self,
        live: &Arc<LiveClaudeSession>,
        stream: Arc<ClaudeSessionStream>,
        band: Arc<Mutex<ClaudeSessionRoutingBand>>,
        receiver: crate::session::arrivals::ClaudeArrivalReceiver,
        level_reports: watch::Receiver<Option<ClaudePermissionMode>>,
        started: &ClaudeStartedSession,
    ) {
        let session_id = live.session_id;
        // A fork's bring-up left the channel on its predecessor's process until now.
        if let Some(channel) = &live.spawn_bound_legs.command_channel
            && let Some(pinned) = live.channel.pinned_process()
        {
            channel.follow(pinned);
        }
        let settings_report = &started.settings_readback.settings_report;
        self.inspector_reads
            .keep_spawn(live, settings_report.auto_memory_enabled, &self.sources);
        self.streams.insert(Arc::clone(&stream));
        // A resume reuses its predecessor's conversation id, which a held record would match.
        self.handshakes.forget_handshake(session_id);
        self.task_services
            .interventions
            .register_routing_band(session_id, Arc::clone(&band));
        self.handshakes.hold_fast_mode(
            session_id,
            &live.provider_session_id,
            &started.initialize.fast_mode,
        );
        self.handshakes.hold_initialize_commands(
            session_id,
            &live.provider_session_id,
            &started.initialize.commands,
        );
        if let Some(limit) =
            ClaudeHelperLimit::limit_of(live.spawn_bound_legs.subagent_policy.as_ref())
        {
            let process = ClaudeHelperProcess {
                band,
                channel: Arc::clone(&live.channel),
                account: live.account.clone(),
            };
            let admitted = lock(&self.helpers).limit_session(&session_id, limit, process);
            answer_admitted_starts(&session_id, admitted).await;
        }
        let account = stream.account();
        let mut task =
            ClaudeSessionTask::new(Arc::clone(&self.task_services), Arc::clone(live), stream);
        tokio::spawn(async move {
            drain_claude_session_arrivals(receiver, &mut task, account).await;
        });
        // No task tracker: the follow ends once the process's record drops at its close, as the
        // arrivals drain ends with its queue.
        tokio::spawn(follow_claude_reported_levels(
            Arc::downgrade(&live.permission_mode),
            level_reports,
            session_id,
            Arc::clone(&self.sources.ports.session_level_followers),
        ));
    }

    // Ends a started process that was not adopted, before its live session existed.
    async fn end_unadopted(
        &self,
        started: &ClaudeStartedSession,
        session_id: SessionId,
        callback_tools: ClaudeCallbackBinding,
        messaging_socket: Option<&Path>,
    ) {
        started.channel.terminate().await;
        self.sources
            .processes
            .remove_exited(session_id, started.identity);
        callback_tools.roll_back();
        if let Some(socket) = messaging_socket {
            ClaudeSessionInboxes::remove_process_socket(session_id, socket).await;
        }
    }

    // Ends a started process whose live session was built and never installed.
    async fn end_unadopted_live(&self, started: &ClaudeStartedSession, live: &LiveClaudeSession) {
        started.channel.terminate().await;
        self.sources
            .processes
            .remove_exited(live.session_id, started.identity);
        if let Some(socket) = &live.messaging_socket {
            ClaudeSessionInboxes::remove_process_socket(live.session_id, socket).await;
        }
    }
}

impl ClaudeCallbackBinding {
    // The spawn failed: its own registry is undone, a shared one stays its owner's.
    fn roll_back(self) {
        match self {
            Self::Own(binding) => binding.rollback(),
            Self::Shared(_) => {}
        }
    }

    fn dispatcher(&self) -> &CallbackToolDispatcher {
        match self {
            Self::Own(binding) => binding.dispatcher(),
            Self::Shared(binding) => binding.dispatcher(),
        }
    }

    fn into_shared(self) -> Arc<CallbackToolSpawnBinding> {
        match self {
            Self::Own(binding) => Arc::new(binding),
            Self::Shared(binding) => binding,
        }
    }
}

// A folder the session's commands are kept from that could not be resolved refuses the start
// naming it; any other failure of the legs is the legs' own.
fn legs_failure(error: ClaudeSpawnLegsError, session_id: SessionId) -> ClaudeEstablishmentError {
    match error {
        ClaudeSpawnLegsError::CredentialPolicy(CredentialPolicyResolveError::DenyPath {
            path,
            cause,
        }) => ClaudeSessionError::Unavailable {
            reason: ClaudeSessionUnavailableReason::CredentialFolderUnresolvable,
            detail: Some(format!("{}: {cause}", path.display())),
            session_id: Some(session_id),
            run_id: None,
        }
        .into(),
        error @ (ClaudeSpawnLegsError::CredentialPolicy(_)
        | ClaudeSpawnLegsError::Environment(_)) => error.into(),
    }
}
