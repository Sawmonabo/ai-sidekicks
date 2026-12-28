//! A session's process brought up and adopted: a create pinned to a new conversation, a resume of
//! one, and a fork at a recorded turn that moves the session onto it. Each holds its slot's claim
//! while it brings the process up, checks the model and level it runs at, carries the output
//! speed and a planning session's Plan onto it, and either installs it as the session's live
//! process, with its stream, routing and task, or ends it; nothing is left half adopted.

use std::error::Error;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SpawnedVersionBindingCarriers;
use sidekicks_provider::driver::session_control::{
    CreateSessionParams, DriverResumeResult, ProviderSessionHandle, ResolvedModel,
};
use sidekicks_provider::run::posture::CredentialPolicyResolveError;
use tokio::sync::watch;

use self::callback_binding::ClaudeCallbackBinding;
use self::errors::ClaudeEstablishmentError;
use self::figures::ClaudeHeldFigures;
use self::resume::ClaudeContinuedTurn;
use self::spawn_request::ClaudeSpawnRequest;
use self::spawn_sources::ClaudeSpawnSources;
use crate::delivery::commands::{ClaudeCommandChannel, ClaudeSessionChannel};
use crate::delivery::stream::ClaudeSessionStreams;
use crate::frame_routing::ClaudeFrameRouting;
use crate::handshake_register::ClaudeHandshakeRegister;
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::routes::ClaudeRunRoutes;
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
mod callback_binding;
mod checks;
pub(crate) mod context;
mod errors;
pub(crate) mod figures;
mod fork;
pub(crate) mod resume;
mod spawn_request;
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
    /// What every live process's task shares.
    pub(crate) task_services: Arc<ClaudeSessionTaskServices>,
    /// The daemon's services a spawn reads.
    pub(crate) sources: Arc<ClaudeSpawnSources>,
    /// Each account's read of its connectors and organization servers.
    pub(crate) account_servers: Arc<ClaudeAccountServerReads>,
    /// What each session's processes showed the inspector.
    pub(crate) inspector_reads: Arc<ClaudeInspectorReads>,
}

// Only the provider's choice is unknown at launch. A fork keeps its predecessor's choices.
enum ClaudeModelCheck {
    Requested(ClaudeHeldCommandChoices),
    Inherited(ClaudeHeldCommandChoices),
    Provider,
}

// One process brought up for a session and the settings it starts with.
struct ClaudeSessionStart {
    claim: ClaudeSlotClaim,
    agent_id: AgentId,
    provider_session_id: String,
    conversation: ClaudeConversationStart,
    saved_title: Option<String>,
    legs: ClaudeSpawnBoundLegs,
    callback_tools: ClaudeCallbackBinding,
    provider_account_id: ProviderAccountId,
    session_mode: SessionMode,
    output_speed: Option<String>,
    establishment: ClaudeUsageEstablishment,
    spawn_binding: ClaudeSpawnBinding,
    model_check: ClaudeModelCheck,
    ultracode: Option<bool>,
    step_bound: Option<SafeInt<1>>,
    // The binding a resume answers once the process is up; `None` for a create or a fork.
    resumed_binding_id: Option<RuntimeBindingId>,
    // Only the undo queue opens this binding after the process comes up.
    restart_fence: Option<watch::Receiver<bool>>,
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
    /// Whether the resume started a process: `false` when it failed or answered a live one.
    pub(crate) has_started_process: bool,
    /// Whether the resume failed because the process it brought up ended before it answered.
    pub(crate) has_process_ended: bool,
    /// The held input or fresh binding the caller must settle before it answers.
    pub(crate) live_turn_to_continue: Option<resume::ClaudeHeldResume>,
}

impl ClaudeSessionEstablishment {
    /// Opens a conversation and returns Claude Code's selection when no model was chosen.
    /// Fails if the slot is held or the process cannot start or confirm its settings.
    pub(crate) async fn create(
        &self,
        params: CreateSessionParams,
    ) -> Result<ProviderSessionHandle, DriverError> {
        let session_id = params.session_id;
        let claim = self.slots.claim_create(session_id)?;
        let provider_session_id = mint_uuid_v7().to_string();
        let request = ClaudeSpawnRequest {
            planning_transcript: None,
            session_id,
            agent_id: params.agent_id,
            model: params.model.as_str().to_owned(),
            execution_posture: params.execution_posture,
            callback_tools: params.callback_tools,
            agent_pack: params.agent_pack,
            agent_settings: params.agent_settings,
            subagent_policy: params.subagent_policy,
            auto_compact_percent: params.auto_compact_percent,
            tool_servers: params.tool_servers,
            output_schema: params.output_schema,
            on_mcp_server_status: params.on_mcp_server_status,
            provider_account_id: params.provider_account_id,
            ultracode: requested_claude_ultracode(&params.options),
            row_values: params.row_values,
            effort: params.effort,
            continued_turn: None,
            conversation_home: None,
            began_at: Timestamp::now(),
        };
        let output_speed = params.output_speed.map(FreeFormText::into_string);
        let (runtime_metadata, (spawned_version, resolved_model)) = self
            .spawn_on_command_channel(request, async |request, context, command_channel| {
                let start = self
                    .compose_start(
                        claim,
                        request,
                        (context, command_channel),
                        provider_session_id.clone(),
                        ClaudeConversationStart::New {
                            provider_session_id: provider_session_id.clone(),
                            use_provider_model: params.use_provider_model,
                        },
                        (params.mode, output_speed),
                        ClaudeUsageEstablishment::Fresh,
                    )
                    .await?;
                let home = start.legs.conversation_home_record();
                Ok((home, self.bring_up_and(start, async |_live| Ok(())).await?))
            })
            .await?;
        // Claude Code resumes by the conversation's id, so the handle is that id.
        Ok(ProviderSessionHandle {
            resolved_model,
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
        request: ClaudeSpawnRequest,
        spawn: Spawn,
    ) -> Result<Spawned, ClaudeEstablishmentError>
    where
        Spawn: AsyncFnOnce(
            ClaudeSpawnRequest,
            crate::spawn::legs::ClaudeSpawnContext,
            Option<Arc<ClaudeCommandChannel>>,
        ) -> Result<Spawned, ClaudeEstablishmentError>,
    {
        // Keep context resolution and process bring-up in one allocation per launch.
        Box::pin(async move {
            let session_id = request.session_id;
            let context = context::resolve_claude_spawn_context(
                &self.sources,
                None,
                request.session_id,
                request.provider_account_id.clone(),
                &request.row_values,
            )
            .await?
            .in_conversation_home(&self.sources, request.conversation_home.as_deref())
            .await
            .map_err(|error| context::ClaudeSpawnContextError::Place(Box::new(error)))?;
            let channels = &self.sources.command_channels;
            let opening = channels
                .open(
                    session_id,
                    context
                        .guest
                        .as_deref()
                        .map(|guest| (&self.sources.spawner, guest)),
                )
                .await
                .map_err(ClaudeEstablishmentError::CommandChannel)?;
            let spawned = spawn(
                request,
                context,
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
        })
        .await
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
        (context, command_channel): (
            crate::spawn::legs::ClaudeSpawnContext,
            Option<Arc<ClaudeCommandChannel>>,
        ),
        provider_session_id: String,
        conversation: ClaudeConversationStart,
        (session_mode, output_speed): (SessionMode, Option<String>),
        establishment: ClaudeUsageEstablishment,
    ) -> Result<ClaudeSessionStart, ClaudeEstablishmentError> {
        let sources = &self.sources;
        let step_bound = context.step_bound;
        let host = sources.ports.callback_tool_host.require_port()?;
        let session_id = request.session_id;
        let requested_spawn = ClaudeRequestedSpawn {
            callback_tools: request.callback_tools.clone(),
            agent_pack: request.agent_pack,
            row_values: request.row_values,
        };
        let provider_account_id = request.provider_account_id;
        let mut legs = build_claude_spawn_bound_legs(
            ClaudeSpawnLegsRequest {
                session_id,
                model: request.model,
                effort: request.effort,
                execution_posture: request.execution_posture,
                subagent_policy: request.subagent_policy,
                auto_compact_percent: request.auto_compact_percent,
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
        // Composition validates all mandated pairs. Only the intended lead may
        // receive these keys, never memory, settings, catalog or tool probes.
        let mut continued_turn = request.continued_turn;
        if let Some(turn) = &mut continued_turn {
            turn.environment = crate::spawn::environment::take_interrupted_turn_resume(
                &mut legs.spawn_environment,
            );
        }
        legs.agent = sources.agent.clone();
        legs.planning_transcript = request.planning_transcript;
        legs.agent_settings = request.agent_settings;
        // Saved agents have exactly their own declared scope, including no notes.
        if legs.agent_settings.is_some() {
            legs.project_id = None;
        }
        self.prepare_memory(&mut legs, &conversation).await?;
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
        let model_check = if conversation.uses_provider_model() {
            ClaudeModelCheck::Provider
        } else {
            ClaudeModelCheck::Requested(self.figures.read_creation_figures(&legs, None))
        };
        Ok(ClaudeSessionStart {
            claim,
            agent_id: request.agent_id,
            provider_session_id,
            conversation,
            saved_title: None,
            legs,
            callback_tools: ClaudeCallbackBinding::Own(binding),
            provider_account_id,
            session_mode,
            output_speed,
            establishment,
            spawn_binding,
            model_check,
            ultracode: request.ultracode,
            step_bound,
            resumed_binding_id: None,
            restart_fence: None,
            requested_spawn,
            continued_turn,
            began_at: request.began_at,
        })
    }

    // The dialog reports the effective switch, including overrides from a settings file's
    // environment. Resolve it before giving the process any note or granting it a folder.
    async fn prepare_memory(
        &self,
        legs: &mut ClaudeSpawnBoundLegs,
        conversation: &ClaudeConversationStart,
    ) -> Result<(), ClaudeEstablishmentError> {
        legs.project_notes = None;
        if !legs.uses_agent_memory() && legs.project_id.is_none() {
            return Ok(());
        }
        let model = conversation.launch_model(&legs.model);
        let allowed = if legs.auto_memory == Some(false) {
            crate::session::memory::ClaudeMemoryLaunch::default()
        } else {
            self.starts.memory_for_launch(legs, model).await?
        };
        if allowed.project
            && let Some(project) = legs.project_id
        {
            legs.project_notes = Some(
                sidekicks_provider::account::memory_import::ProjectNotes::select(
                    &self.sources.data_folder,
                    &crate::DESCRIPTOR,
                    legs.guest.as_deref(),
                    project,
                )
                .await
                .map_err(ClaudeEstablishmentError::AgentMemory)?,
            );
        }
        if !allowed.agents {
            legs.disable_agent_memory();
            return Ok(());
        }
        if let Some(agent) = &mut legs.agent_settings {
            agent
                .apply_memory_switch(true, legs.guest.as_deref())
                .await
                .map_err(ClaudeEstablishmentError::AgentMemory)?;
        }
        if let Some(policy) = &mut legs.subagent_policy {
            policy
                .enable_memory(legs.guest.as_deref())
                .await
                .map_err(ClaudeEstablishmentError::AgentMemory)?;
        }
        Ok(())
    }

    // Brings the process up, checks it, runs `before_install` on it, then installs it as the
    // session's live process and starts its task; any failure ends the process and undoes its
    // registry, the claim restores what the slot held, and a session no process runs on any more
    // has its earlier start's settings notices ended.
    async fn bring_up_and<BeforeInstall>(
        &self,
        start: ClaudeSessionStart,
        before_install: BeforeInstall,
    ) -> Result<(SpawnedVersionBindingCarriers, Option<ResolvedModel>), ClaudeEstablishmentError>
    where
        BeforeInstall: AsyncFnOnce(&Arc<LiveClaudeSession>) -> Result<(), ClaudeEstablishmentError>,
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
        error @ (ClaudeSpawnLegsError::CredentialPolicy(_)
        | ClaudeSpawnLegsError::Skills(_)
        | ClaudeSpawnLegsError::Environment(_)) => error.into(),
    }
}
