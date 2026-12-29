//! A session's process brought up: the command line composed from its legs, the process started
//! with its reader running, then `initialize` with the callbacks and servers the process
//! needs, the summarized thinking display and the settings readback, any failure ending the
//! process and failing the spawn, since nothing runs on a half-set process.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::callback_tool::CallbackToolDispatcher;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{BRIDGE_TOOLS, HelperServer, PackAgent};
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::git_folder::protected_set::ProtectedGitNames;
use sidekicks_provider::port::in_process_tool_servers::{
    InProcessToolServers, SpawnInProcessToolServers, ToolServerSecretError,
};
use sidekicks_provider::port::tool_server_route::{ToolServerConversation, ToolServerSpawn};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;

use crate::DESCRIPTOR;
use crate::hooks::registration::{MainAgent, compose_claude_initialize_request};
use crate::mcp::config::{
    ClaudeLaunchProbe, list_claude_session_config_homes, read_claude_session_tool_servers,
    record_unread_switches,
};
use crate::session::added_folders::{
    ClaudeAddedFolder, ClaudeAddedFolderPlaces, ClaudeAddedFoldersError, read_claude_added_folders,
};
use crate::session::answered_commands::{ClaudeAttachedAdvisor, read_claude_attached_advisor};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::ignored_settings::{ClaudeSettingsReport, read_claude_settings_report};
use crate::session::inspector_reads::ClaudeMemoryAnswer;
use crate::session::permission_level::claude_permission_mode_for;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{
    ClaudeCodeProcess, ClaudeProcessLaunch, ClaudeProcessLifetime, ClaudeProcessListener,
    ClaudeTurnHolds,
};
use crate::session::rules::ClaudeRulesError;
use crate::session::transport::channel::{
    ClaudeProcessChannel, request_thinking_summaries, set_claude_model,
};
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSettingsReply,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::{ClaudeUltracodeReading, read_claude_ultracode};
use crate::spawn::arguments::{
    ClaudeArgumentsRequest, ClaudeConversationStart, ClaudeToolServerSources,
    compose_claude_arguments,
};
use crate::spawn::environment::with_headless_defaults;
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher, initialize_reply};
use crate::spawn::settings::launch_held::ClaudeLaunchHeldRules;
use crate::spawn::settings::{
    ClaudeLaunchSettings, ClaudePermissionsRequest, ClaudePreApprovals, ClaudeSessionAdvisor,
    compose_claude_spawn_settings, compose_claude_start_permissions,
};
use crate::tools::ClaudeAgentTools;

/// What every process of one session is spawned from.
#[derive(Clone)]
pub(crate) struct ClaudeSessionSpawn<'a> {
    /// The legs the process starts with.
    pub(crate) legs: &'a ClaudeSpawnBoundLegs,
    /// The session's own standing rules, sent right after its `initialize`.
    pub(crate) session_rules: &'a [ProviderAskRule],
    /// The session's step bound, `None` where it sets none.
    pub(crate) step_bound: Option<u32>,
    /// The daemon's in-process tool servers the spawn opened; `None` for a spawn that reaches
    /// none.
    pub(crate) in_process_servers: Option<&'a Arc<dyn SpawnInProcessToolServers>>,
    /// How the place the process runs in spells paths.
    pub(crate) path_rules: PathRules,
    /// Where the person's and the other account homes' Claude Code config is read from, for a
    /// process that loads the person's own tool servers; `None` for one that loads none of them.
    pub(crate) config_sources: Option<&'a ClaudeSpawnSources>,
}

/// What one session process is brought up from.
#[derive(Clone)]
pub(crate) struct ClaudeBringUpRequest<'a> {
    /// Whether this process can ask for a fresh copy of its plan after compaction.
    pub(crate) has_hand_off_plan: bool,
    /// The agent whose requested model needs confirmation before permissions are calculated.
    pub(crate) confirm_model_for: Option<AgentId>,
    /// What the session's processes are spawned from.
    pub(crate) spawn: ClaudeSessionSpawn<'a>,
    /// The conversation the process runs, named in its diagnostics.
    pub(crate) provider_session_id: String,
    /// The account the process runs on, a session's shared with its stream.
    pub(crate) account: ClaudeProcessAccount,
    /// How the conversation starts.
    pub(crate) conversation: ClaudeConversationStart,
    /// Takes what the process writes.
    pub(crate) listener: Arc<dyn ClaudeProcessListener>,
    /// The session turn its reader releases at a turn-ending lead `result`; `None` for a process
    /// that holds no session turn.
    pub(crate) turn_holds: Option<ClaudeTurnHolds>,
    /// The mode it starts in in place of its level's own, as `--permission-mode` names it; `None`
    /// starts in the level's.
    pub(crate) permission_mode: Option<ClaudePermissionMode>,
    /// The socket the process listens on for other sessions' messages; `None` for a process
    /// no inbox passes messages to.
    pub(crate) messaging_socket: Option<&'a Path>,
    /// Whether the person sees the process, which decides whether their hooks run in it.
    pub(crate) visibility: ClaudeRunVisibility,
}

/// Whether the person sees a process the app starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeRunVisibility {
    /// A process of the person's session, or a turn they asked for: their hooks run in it.
    Seen,
    /// A process no one watches: none of the person's hooks run in it, and where it needs no tool,
    /// it is offered none.
    Hidden {
        /// Whether its model is offered any tool.
        offers_tools: bool,
    },
}

/// What a `get_settings` reply says the process runs with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeSettingsReadback {
    /// The same memory answer that authorized this process's initial file grants.
    pub(crate) memory: ClaudeMemoryAnswer,
    /// The policy facts Claude Code reported with this process's settings.
    pub(crate) mcp_restrictions: crate::mcp::loads::ClaudeMcpRestrictions,
    /// The settings Claude Code dropped, the source whose retention is in force, and the effective
    /// `autoMemoryEnabled`.
    pub(crate) settings_report: ClaudeSettingsReport,
    /// The advisor Claude Code says it attaches.
    pub(crate) attached_advisor: ClaudeAttachedAdvisor,
    /// The effective `advisorModel`, `Unpicked` where the reply carries no effective settings.
    pub(crate) resolved_advisor: ClaudeSessionAdvisor,
    /// Ultracode's state, where the build reports it.
    pub(crate) ultracode: Option<ClaudeUltracodeReading>,
    /// The effort level Claude Code says it applies; `None` where it reports none, as on a model
    /// with no effort.
    pub(crate) applied_effort: Option<String>,
    /// The folders the person's own settings add beyond the session's working folder.
    pub(crate) added_folders: Vec<ClaudeAddedFolder>,
}

/// A process brought up, with what it declared.
pub(crate) struct ClaudeBroughtUp {
    /// The local entries on the command line that Claude Code reports as dynamic.
    pub(crate) local_server_names: Vec<String>,
    /// Config locations checked for this launch.
    pub(crate) declaration_files: Option<crate::mcp::config::ClaudePersonConfigFiles>,
    /// The process.
    pub(crate) process: Arc<ClaudeCodeProcess>,
    /// What its `initialize` reply declared.
    pub(crate) initialize: ClaudeInitializeDeclaration,
    /// What its settings read back.
    pub(crate) settings_readback: ClaudeSettingsReadback,
    /// The rules and sandbox it holds from its launch.
    pub(crate) launch_held_rules: ClaudeLaunchHeldRules,
}

// Auxiliary launches never select a main agent. A real conversation may have
// helpers turned off, so its private declarations cannot depend on that pack.
async fn selected_main<'a>(
    legs: &'a ClaudeSpawnBoundLegs,
    sources: Option<&ClaudeSpawnSources>,
    accepts_inline: bool,
) -> Result<Option<MainAgent<'a>>, DriverError> {
    let Some(settings) = legs.agent_settings.as_ref() else {
        return Ok(None);
    };
    let (Some(access), Some((id, role))) = (
        crate::tools::native_access(settings),
        settings.native_role.as_ref(),
    ) else {
        return Ok(None);
    };
    let servers = if let Some(revision) = role.inline_revision.as_ref().filter(|_| accepts_inline) {
        let sources = sources.ok_or_else(|| {
            DriverError::Internal(
                "The selected sidekick's tool servers could not be checked.".into(),
            )
        })?;
        let library = sources
            .ports
            .session_packs
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Some(
            library
                .role_servers(
                    legs.session_id,
                    DESCRIPTOR.provider_id(),
                    *id,
                    revision.clone(),
                )
                .await?,
        )
    } else {
        role.servers
            .as_ref()
            .map(|names| names.iter().cloned().map(HelperServer::Named).collect())
    };
    Ok(Some(MainAgent {
        role,
        settings,
        access,
        servers,
    }))
}

/// Brings one session process up on `executable`, the build resolved at this spawn, so a relaunch
/// runs whatever the command names now, in the request's mode where given and else its level's own.
/// A managed launch reads the same switches without adding personal entries. Unread switches
/// withhold external servers or fail the start when Claude Code forbids strict mode. Failure to
/// compose settings, start the process or configure it also ends the launch.
pub(crate) async fn bring_up_claude_process(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    request: ClaudeBringUpRequest<'_>,
) -> Result<ClaudeBroughtUp, ClaudeLaunchError> {
    // An option rejection precedes the stream entirely. Never resubmit a
    // continuation or retry a failed handshake, hook or provider request.
    let persistent = request.turn_holds.is_some()
        && !matches!(request.conversation, ClaudeConversationStart::Unkept { .. });
    if persistent {
        match launch_session(launcher, executable, request.clone(), true).await {
            Err(ClaudeLaunchError::MirrorUnsupported) => {
                tracing::warn!(
                    "Claude Code rejected transcript mirroring, using native events only"
                );
            }
            result => return result,
        }
    }
    launch_session(launcher, executable, request, false).await
}

async fn launch_session(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    request: ClaudeBringUpRequest<'_>,
    mirror: bool,
) -> Result<ClaudeBroughtUp, ClaudeLaunchError> {
    let mut spawn = request.spawn;
    let legs = spawn.legs;
    if legs.guest.is_some() {
        spawn.path_rules = PathRules::Posix;
    }
    // The launch's own rules, which a process that continues a turn holds before any folder the
    // person's settings add is read.
    let sandboxed = legs
        .execution_posture
        .as_ref()
        .is_some_and(|posture| posture.permission_level() == PermissionLevel::Sandboxed);
    if let Some(notes) = &legs.project_notes {
        notes
            .verify()
            .await
            .map_err(|error| ClaudeLaunchError::MemoryUnavailable(Some(error)))?;
    }
    let has_notes = legs.has_active_agent_memory() || legs.project_notes.is_some();
    let read_memory =
        request.turn_holds.is_some() || has_notes || sandboxed && legs.can_grant_memory();
    let git = if sandboxed {
        ProtectedGitNames::read(
            &legs.working_directory,
            legs.git_common_folder.as_deref(),
            legs.guest.as_deref(),
        )
        .await
        .map_err(ClaudeRulesError::GitPaths)?
    } else {
        None
    };
    let (mut settings, mut launch_held_rules) = {
        let start_permissions = compose_claude_session_start_permissions(
            &spawn,
            ClaudePreApprovals::Kept,
            &[],
            None,
            git.as_ref(),
        )?;
        let mut settings = Box::new(compose_claude_spawn_settings(legs));
        let held = settings.hold_from_launch(legs, &start_permissions);
        (settings, held)
    };
    let has_managed_mcp_file = launcher.has_managed_mcp_file(executable).await?;
    let mut uses_launch_switches = false;
    let mut persons_servers = None;
    let mut declaration_files = None;
    let loads_external = has_managed_mcp_file
        || ClaudeAgentTools::of(legs).is_none_or(|tools| tools.loads_servers());
    if loads_external && let Some(sink) = &legs.on_mcp_server_status {
        sink.begin_native_launch();
    }
    if let Some(sources) = spawn.config_sources.filter(|_| loads_external) {
        let homes = list_claude_session_config_homes(
            sources,
            &legs.spawn_environment,
            legs.guest.as_deref(),
        )
        .await
        .map_err(ClaudeLaunchError::ServerSwitches)?;
        match read_claude_session_tool_servers(
            &homes,
            legs.on_mcp_server_status.as_ref(),
            has_managed_mcp_file,
            ClaudeLaunchProbe {
                launcher,
                executable,
                account: request.account.read(),
                payer: &legs.payer.folders,
                settings: &settings,
                working_directory: &legs.working_directory,
            },
        )
        .await
        {
            Ok(read) => {
                if read.use_launch_exclusions {
                    uses_launch_switches = true;
                    settings.exclude_mcp_servers(read.exclusions.clone());
                }
                settings.keep_out_mcpjson_servers(&read.disabled_mcpjson_server_names);
                persons_servers = Some(read);
                declaration_files = Some(homes.person);
            }
            Err(error) => {
                record_unread_switches(request.account.read(), &error);
                // A managed file forbids strict mode. Do not start a process that
                // might connect to a server the person switched off.
                if has_managed_mcp_file {
                    return Err(ClaudeLaunchError::ServerSwitches(error));
                }
                uses_launch_switches = true;
            }
        }
    }
    launch_held_rules.uses_launch_switches = uses_launch_switches;
    if let Some(read) = &mut persons_servers {
        launch_held_rules.withheld_bindings = std::mem::take(&mut read.withheld_bindings);
    }
    let tool_servers = match &persons_servers {
        _ if has_managed_mcp_file => ClaudeToolServerSources::Managed,
        Some(read) => ClaudeToolServerSources::Persons {
            person_config: read.person_config.as_deref(),
        },
        None => ClaudeToolServerSources::NoneOfThePersons,
    };
    settings.disable_all_hooks = matches!(request.visibility, ClaudeRunVisibility::Hidden { .. });
    let offers_tools = !matches!(
        request.visibility,
        ClaudeRunVisibility::Hidden {
            offers_tools: false
        }
    );
    // The title, generation and prompt workers need no callbacks. A held task
    // resumes a real conversation and still needs its registered servers.
    let tool_free_worker = !offers_tools
        && matches!(
            request.conversation,
            ClaudeConversationStart::Unkept {
                resume_handle: None
            }
        )
        && spawn.in_process_servers.is_none();
    // A fork's predecessor keeps running on the session's channel until the fork is adopted, which
    // binds the channel then, so a fork that fails leaves it on the predecessor's process.
    let binds_command_channel =
        !matches!(request.conversation, ClaudeConversationStart::Fork { .. });
    let is_session = request.turn_holds.is_some();
    let main = if is_session {
        selected_main(
            legs,
            spawn.config_sources,
            persons_servers.is_some() && !has_managed_mcp_file,
        )
        .await?
    } else {
        None
    };
    let (mut arguments, private_rules) = compose_claude_arguments(&ClaudeArgumentsRequest {
        main_agent: main.as_ref().map(|selection| selection.role.name.as_str()),
        agent: legs.agent_settings.as_ref(),
        model: &legs.model,
        effort: legs.effort.as_ref(),
        permission_mode: claude_spawn_permission_mode(
            request.permission_mode,
            legs.execution_posture.as_ref(),
        ),
        output_schema: legs.output_schema.as_ref(),
        subagent_policy: legs.subagent_policy.as_ref(),
        step_bound: spawn.step_bound,
        tool_servers,
        conversation: request.conversation,
        messaging_socket: request.messaging_socket,
        offers_tools,
    });
    // Only a persistent, interactive session can run a typed skill in its own helper tree.
    if mirror {
        arguments.push(crate::spawn::arguments::SESSION_MIRROR.to_owned());
    }
    if tool_free_worker {
        settings.hooks = None;
    }
    if offers_tools {
        crate::session_pack::apply_pack(
            &sidekicks_std::mutex_lock::lock(&legs.skill_pack),
            &mut arguments,
            &mut settings,
        );
    }
    // Start with only the daemon's own server. The provider's first status reply decides
    // which external servers it admits before any signed-in connection is registered.
    let (local_server_names, project_tool_servers) =
        persons_servers.as_mut().map_or_default(|read| {
            (
                std::mem::take(&mut read.local_server_names),
                read.project_servers.take(),
            )
        });
    let in_process_servers = spawn
        .in_process_servers
        .map_or_default(|servers| servers.server_names());
    let process = launcher
        .start(
            ClaudeProcessLaunch {
                lifetime: ClaudeProcessLifetime::Session,
                guest: executable.guest.clone(),
                start: executable.start.clone(),
                arguments,
                settings: ClaudeLaunchSettings::Daemon(settings),
                project_tool_servers,
                environment: with_headless_defaults(
                    executable.environment.clone(),
                    spawn.path_rules,
                    launcher
                        .settings
                        .as_ref()
                        .map(|s| s.command_search.as_ref()),
                )
                .await?,
                working_folder: legs.working_directory.clone(),
                provider_session_id: request.provider_session_id,
                account: request.account,
                token: Some(legs.payer.launch_token()),
                telemetry_target: None,
            },
            request.listener,
            request.turn_holds,
        )
        .await?;
    if binds_command_channel && let Some(channel) = &legs.command_channel {
        if let Some(pinned) = process.pinned_process() {
            channel.follow(pinned);
        } else if let Some(key) = process.guest_key()
            && let Err(error) = channel.follow_guest(key).await
        {
            process.terminate().await;
            if mirror && process.mirror_unsupported() {
                return Err(ClaudeLaunchError::MirrorUnsupported);
            }
            return Err(ClaudeLaunchError::Spawn(error));
        }
    }
    // disableAllHooks suppresses personal hooks but leaves SDK callbacks active.
    let mut initialize = if tool_free_worker {
        ClaudeControlRequest::bare_initialize()
    } else {
        compose_claude_initialize_request(
            legs,
            persons_servers
                .as_ref()
                .filter(|_| offers_tools)
                .map(|read| crate::hooks::registration::HelperServers {
                    bindings: &read.bindings,
                    switches: &read.exclusions,
                    rejected: &read.disabled_mcpjson_server_names,
                    managed: has_managed_mcp_file,
                }),
            main,
            in_process_servers,
            legs.command_channel.is_some(),
            request.has_hand_off_plan,
        )
    };
    if let ClaudeControlRequest::Initialize {
        disallowed_tools,
        forward_subagent_text,
        ..
    } = &mut initialize
    {
        *disallowed_tools = private_rules;
        // Only live conversations have a router that can bind each nested message.
        *forward_subagent_text = is_session.then_some(true);
    }
    match configure(
        &process,
        legs.effort.as_ref(),
        initialize,
        request
            .confirm_model_for
            .map(|agent| (agent, legs.model.as_str())),
        read_memory.then_some(legs.session_id),
        &ClaudeAddedFolderPlaces::of(
            &legs.working_folders,
            &legs.spawn_environment,
            legs.path_rules(),
        ),
        |reading| {
            // Preflight approved the prompt before launch. Once prepared, it cannot be
            // removed from this process if the live policy no longer allows it.
            if has_notes && !reading.memory.grants_for(legs) {
                return Err(ClaudeLaunchError::MemoryUnavailable(None));
            }
            compose_claude_session_start_permissions(
                &spawn,
                ClaudePreApprovals::Kept,
                &reading.added_folders,
                Some(&reading.memory),
                git.as_ref(),
            )
            .map_err(ClaudeLaunchError::from)
        },
    )
    .await
    {
        Ok((initialize, settings_readback)) => Ok(ClaudeBroughtUp {
            local_server_names,
            declaration_files,
            process,
            initialize,
            settings_readback,
            launch_held_rules,
        }),
        Err(error) => {
            process.terminate().await;
            if mirror && process.mirror_unsupported() {
                Err(ClaudeLaunchError::MirrorUnsupported)
            } else {
                Err(error)
            }
        }
    }
}

/// The flag settings a process of `spawn`'s session is sent right after `initialize`, from its
/// legs, the session's own rules and the folders the person's settings add, `added_folders`,
/// pre-approved what `pre_approvals` keeps. Fails as the session's own rules fail to compose.
pub(crate) fn compose_claude_session_start_permissions(
    spawn: &ClaudeSessionSpawn<'_>,
    pre_approvals: ClaudePreApprovals<'_>,
    added_folders: &[ClaudeAddedFolder],
    memory: Option<&ClaudeMemoryAnswer>,
    git: Option<&ProtectedGitNames>,
) -> Result<ClaudeFlagSettings, ClaudeRulesError> {
    let legs = spawn.legs;
    compose_claude_start_permissions(
        &ClaudePermissionsRequest {
            credential_deny_paths: &legs.credential_deny_paths,
            memory_folders: &legs
                .file_memory_folders(memory.is_some_and(|answer| answer.grants_for(legs))),
            working_folders: &legs.working_folders,
            session_rules: spawn.session_rules,
            path_rules: spawn.path_rules,
            background_work: &legs.background_work,
            added_folders,
        },
        legs.execution_posture.as_ref(),
        legs.command_channel.as_deref(),
        &legs.sandbox_write_denials(),
        pre_approvals,
        git,
    )
}

/// Apply the requested model default in memory. Fail if the provider refuses the change.
pub(super) async fn apply_model_default(
    process: &dyn ClaudeProcessChannel,
    effort: Option<&RequestedEffort>,
) -> Result<(), ClaudeLaunchError> {
    // The model's own default is a flag setting, never `/effort auto`, which rewrites the person's
    // settings file; sent before the read-back, so the level it reports is the one applied.
    if matches!(effort, Some(RequestedEffort::ModelDefault)) {
        process
            .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                settings: ClaudeFlagSettings {
                    effort_level: Some(None),
                    ..ClaudeFlagSettings::default()
                },
            })
            .await?;
    }
    Ok(())
}

/// A model absent from the listing must be accepted by Claude before reading its dialog.
/// Fail with the provider's refusal when the requested model is unavailable.
pub(crate) async fn confirm_requested_model(
    channel: &dyn ClaudeProcessChannel,
    initialize: &ClaudeInitializeDeclaration,
    request: Option<(AgentId, &str)>,
) -> Result<(), ClaudeLaunchError> {
    if let Some((agent, model)) = request
        && initialize.offered_model(model).is_none()
    {
        set_claude_model(channel, agent, model).await?;
    }
    Ok(())
}

/// Refuse a turn if the provider failed to confirm its requested tool exclusions.
pub(super) fn confirm_exclusions(
    response: Option<&serde_json::value::RawValue>,
) -> Result<(), ClaudeLaunchError> {
    #[derive(serde::Deserialize)]
    struct Applied {
        disallowed_tools_applied: bool,
    }
    let missing = || ClaudeLaunchError::Unanswered {
        what: "the requested tool restrictions".to_owned(),
    };
    let applied: Applied = serde_json::from_str(response.ok_or_else(missing)?.get())
        .map_err(ClaudeLaunchError::InitializeUnreadable)?;
    applied
        .disallowed_tools_applied
        .then_some(())
        .ok_or_else(missing)
}

// `initialize`, the model's default effort where the session asks for it, the settings readback,
// the session's rules and sandbox and the thinking display, in order: the readback names the
// folders the person's settings add, resolved in `places`, which the rules
// `compose_start_permissions` makes of them cover, and rules sent before any turn are replaced
// whole by each later send, where a launch value would stack under it.
async fn configure(
    process: &ClaudeCodeProcess,
    effort: Option<&RequestedEffort>,
    initialize: ClaudeControlRequest,
    model: Option<(AgentId, &str)>,
    memory_session: Option<SessionId>,
    places: &ClaudeAddedFolderPlaces<'_>,
    compose_start_permissions: impl FnOnce(
        &ClaudeSettingsReadback,
    ) -> Result<ClaudeFlagSettings, ClaudeLaunchError>,
) -> Result<(ClaudeInitializeDeclaration, ClaudeSettingsReadback), ClaudeLaunchError> {
    let restricted = matches!(
        &initialize,
        ClaudeControlRequest::Initialize {
            disallowed_tools: Some(_),
            ..
        }
    );
    let response = process.send_initialize(initialize).await?;
    if restricted {
        confirm_exclusions(response.response.as_deref())?;
    }
    let initialize =
        initialize_reply::read_claude_initialize_declaration(response.response.as_deref());
    confirm_requested_model(process, &initialize, model).await?;
    apply_model_default(process, effort).await?;
    let settings = process
        .send_control_request(ClaudeControlRequest::GetSettings {})
        .await?;
    let reply = ClaudeSettingsReply::read(settings.response.as_deref());
    let mut settings_readback = read_settings_readback(&reply, places)?;
    if let Some(session_id) = memory_session {
        settings_readback.memory = ClaudeMemoryAnswer::ask(
            process,
            session_id,
            settings_readback.settings_report.managed_memory,
        )
        .await;
    }
    process
        .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
            settings: compose_start_permissions(&settings_readback)?,
        })
        .await?;
    request_thinking_summaries(process).await?;
    Ok((initialize, settings_readback))
}

// Fails as the folders the person's settings add cannot be read.
fn read_settings_readback(
    reply: &ClaudeSettingsReply,
    places: &ClaudeAddedFolderPlaces<'_>,
) -> Result<ClaudeSettingsReadback, ClaudeAddedFoldersError> {
    let effective = reply.effective.as_ref();
    // An `effective` naming no `advisorModel` resolves to no advisor.
    let resolved_advisor = effective.map_or(ClaudeSessionAdvisor::Unpicked, |effective| {
        ClaudeSessionAdvisor::of(effective.get("advisorModel").and_then(Value::as_str))
    });
    Ok(ClaudeSettingsReadback {
        memory: ClaudeMemoryAnswer::unread(),
        mcp_restrictions: crate::mcp::loads::ClaudeMcpRestrictions::read(reply),
        settings_report: read_claude_settings_report(reply),
        resolved_advisor,
        attached_advisor: read_claude_attached_advisor(reply),
        ultracode: read_claude_ultracode(reply),
        applied_effort: reply.applied_effort(),
        added_folders: read_claude_added_folders(reply, places)?,
    })
}

/// Opens `servers`, the daemon's in-process tool servers once registered, for one spawn of
/// the session's `conversation`, its calls answered by `dispatcher`; `None` while none are
/// registered. Fails when the spawn's secret cannot be minted.
pub(crate) fn open_claude_tool_servers(
    servers: Option<&Arc<dyn InProcessToolServers>>,
    legs: &ClaudeSpawnBoundLegs,
    conversation: ToolServerConversation,
    dispatcher: &CallbackToolDispatcher,
    agents: Option<&[PackAgent]>,
) -> Result<Option<Arc<dyn SpawnInProcessToolServers>>, ToolServerSecretError> {
    servers
        .map(|servers| {
            let mut bridge = crate::agent_list::bridge_listing(legs, agents);
            // Staged review and task cleanup use fresh routes without a caller's
            // delegation scope. A real conversation may have an empty eligible pack.
            if agents.is_none() {
                bridge
                    .callbacks
                    .retain(|name| !BRIDGE_TOOLS.contains(&name.as_str()));
            }
            servers.open(ToolServerSpawn {
                session_id: legs.session_id,
                bridge,
                conversation,
                provider: DESCRIPTOR.provider_id(),
                dispatcher: Arc::clone(dispatcher),
                // Claude Code's hooks reach the daemon by its own hook callbacks, never a row.
                hook_tools: None,
            })
        })
        .transpose()
}

/// The mode a process starts in: `requested` where given, else the mode the posture's level runs
/// in, Read-only's for a process with no posture.
pub(crate) fn claude_spawn_permission_mode(
    requested: Option<ClaudePermissionMode>,
    posture: Option<&ExecutionPosture>,
) -> ClaudePermissionMode {
    requested.unwrap_or_else(|| {
        claude_permission_mode_for(posture.map(ExecutionPosture::permission_level))
    })
}

#[cfg(test)]
mod tests;
