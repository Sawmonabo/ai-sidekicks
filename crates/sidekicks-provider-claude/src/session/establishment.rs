//! A session's process brought up and adopted: a create pinned to a new conversation, a resume of
//! one, and a fork at a recorded turn that moves the session onto it. Each holds its slot's claim
//! while it brings the process up, checks the model and level it runs at, carries the output
//! speed and a planning session's Plan onto it, and either installs it as the session's live
//! process, with its stream, routing and task, or ends it; nothing is left half adopted.

use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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
use sidekicks_provider::callback_tools::spawn_binding::CallbackToolSpawnBinding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, DriverResumeResult, ProviderSessionHandle, SessionToolServer,
    SubagentPolicy,
};
use sidekicks_provider::run::posture::CredentialPolicyResolveError;

use self::errors::ClaudeEstablishmentError;
use self::figures::ClaudeHeldFigures;
use self::resume::ClaudeContinuedTurn;
use self::spawn_sources::ClaudeSpawnSources;
use crate::delivery::commands::{ClaudeCommandChannel, ClaudeSessionChannel};
use crate::delivery::stream::ClaudeSessionStreams;
use crate::frame_routing::ClaudeFrameRouting;
use crate::handshake_register::ClaudeHandshakeRegister;
use crate::hooks::helper_limit::ClaudeHelperLimit;
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::routes::ClaudeRunRoutes;
use crate::run::start::claude_session_unavailable;
use crate::session::account_servers::ClaudeAccountServerReads;
use crate::session::arrivals::task::ClaudeSessionTaskServices;
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::inspector_reads::ClaudeInspectorReads;
use crate::session::slots::{ClaudeSessionSlots, ClaudeSlotClaim};
use crate::session::state::{
    ClaudeHeldCommandChoices, ClaudeRequestedSpawn, ClaudeSpawnBinding, ClaudeUsageEstablishment,
    LiveClaudeSession,
};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::requested_claude_ultracode;
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::installed_build::ClaudeProcessStarts;
use crate::spawn::legs::{
    ClaudeCallbackToolRegistry, ClaudeSpawnLegServices, ClaudeSpawnLegsError,
    ClaudeSpawnLegsRequest, bind_claude_callback_tools, build_claude_spawn_binding,
    build_claude_spawn_bound_legs,
};

mod adoption;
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
        let (runtime_metadata, spawned_version) = self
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
                let home = start.legs.conversation_home_record();
                Ok((home, self.bring_up(start).await?))
            })
            .await?;
        // Claude Code resumes by the conversation's id, so the handle is that id.
        Ok(ProviderSessionHandle {
            resume_handle: provider_session_id.clone(),
            provider_session_id,
            spawned_version,
            runtime_metadata,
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
        error @ (ClaudeSpawnLegsError::HomeRetention(_)
        | ClaudeSpawnLegsError::CredentialPolicy(_)
        | ClaudeSpawnLegsError::Environment(_)) => error.into(),
    }
}
