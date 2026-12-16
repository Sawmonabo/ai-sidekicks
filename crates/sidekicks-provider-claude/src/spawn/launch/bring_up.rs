//! A session's process brought up: the command line composed from its legs, the process started
//! with its reader running, then `initialize` with the daemon's hooks and in-process tool
//! servers, the summarized thinking display and the settings readback, any failure ending the
//! process and failing the spawn, since nothing runs on a half-set process.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::callback_tool::CallbackToolDispatcher;
use sidekicks_provider::driver::native_helpers::PackAgent;
use sidekicks_provider::driver::session_control::{RequestedEffort, SubagentPolicy};
use sidekicks_provider::port::in_process_tool_servers::{
    InProcessToolServers, SpawnInProcessToolServers, ToolServerSecretError,
};
use sidekicks_provider::port::tool_server_route::{ToolServerConversation, ToolServerSpawn};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use crate::DESCRIPTOR;
use crate::hooks::registration::compose_claude_initialize_request;
use crate::mcp::config::{
    list_claude_session_config_homes, mirror_claude_switch_offs, read_claude_session_tool_servers,
};
use crate::mcp::organization::has_readable_managed_mcp_file;
use crate::session::added_folders::{
    ClaudeAddedFolder, ClaudeAddedFolderPlaces, ClaudeAddedFoldersError, read_claude_added_folders,
};
use crate::session::answered_commands::{ClaudeAttachedAdvisor, read_claude_attached_advisor};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::ignored_settings::{ClaudeSettingsReport, read_claude_settings_report};
use crate::session::permission_level::claude_permission_mode_for;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{
    ClaudeCodeProcess, ClaudeProcessLaunch, ClaudeProcessListener, ClaudeTurnHolds,
};
use crate::session::rules::ClaudeRulesError;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSettingsReply,
    ClaudeThinkingDisplay,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::{ClaudeUltracodeReading, read_claude_ultracode};
use crate::spawn::arguments::{
    ClaudeArgumentsRequest, ClaudeConversationStart, ClaudeToolServerSources,
    compose_claude_arguments,
};
use crate::spawn::launch::{ClaudeLaunchError, ClaudeProcessLauncher, initialize_reply};
use crate::spawn::settings::launch_held::ClaudeLaunchHeldRules;
use crate::spawn::settings::{
    ClaudeLaunchSettings, ClaudePermissionsRequest, ClaudePreApprovals, ClaudeSessionAdvisor,
    compose_claude_spawn_settings, compose_claude_start_permissions,
};
use crate::tools::ClaudeAgentTools;

/// What every process of one session is spawned from.
pub(crate) struct ClaudeSessionSpawn<'a> {
    /// The legs the process starts with.
    pub(crate) legs: &'a ClaudeSpawnBoundLegs,
    /// The helpers this process can reach on another provider.
    pub(crate) agent_pack: &'a [PackAgent],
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
pub(crate) struct ClaudeBringUpRequest<'a> {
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
    /// What the process may do unasked; with only deny rules, it loads none of the person's
    /// settings files.
    pub(crate) pre_approvals: ClaudePreApprovals<'a>,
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
    /// The process.
    pub(crate) process: Arc<ClaudeCodeProcess>,
    /// What its `initialize` reply declared.
    pub(crate) initialize: ClaudeInitializeDeclaration,
    /// What its settings read back.
    pub(crate) settings_readback: ClaudeSettingsReadback,
    /// The rules and sandbox it holds from its launch.
    pub(crate) launch_held_rules: ClaudeLaunchHeldRules,
}

/// Brings one session process up on `executable`, the build resolved at this spawn, so a relaunch
/// runs whatever the command names now, in the request's mode where given and else its level's own.
/// A process given config sources has the person's own tool servers, as Claude Code loads them in
/// its folder, the servers the person switched off for the project, or a chat's own, mirrored into
/// its account home and the `.mcp.json` names kept out, read fresh at each start; under an
/// administrator's MCP file it loads only what that file and the daemon give. Fails with the
/// settings' composition error, the start's error, or a request's failure or refusal, the process
/// then terminated; a config file that cannot be read fails nothing.
pub(crate) async fn bring_up_claude_process(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    request: ClaudeBringUpRequest<'_>,
) -> Result<ClaudeBroughtUp, ClaudeLaunchError> {
    let spawn = request.spawn;
    let legs = spawn.legs;
    // The launch's own rules, which a process that continues a turn holds before any folder the
    // person's settings add is read.
    let start_permissions =
        compose_claude_session_start_permissions(&spawn, request.pre_approvals, &[])?;
    let mut settings = compose_claude_spawn_settings(legs);
    let has_managed_mcp_file =
        has_readable_managed_mcp_file(DESCRIPTOR.managed_settings_folder().as_deref()).await;
    let mut persons_servers = None;
    let tool_servers = match spawn.config_sources {
        // Claude Code loads only the administrator's servers and the daemon's, so nothing of the
        // person's is read or kept out.
        _ if has_managed_mcp_file => ClaudeToolServerSources::Managed,
        _ if ClaudeAgentTools::of(legs)
            .is_some_and(|tools| tools.server_names().next().is_none()) =>
        {
            ClaudeToolServerSources::NoneOfThePersons
        }
        None => ClaudeToolServerSources::NoneOfThePersons,
        Some(sources) => {
            let homes = list_claude_session_config_homes(sources, &legs.spawn_environment).await;
            let read = persons_servers
                .insert(read_claude_session_tool_servers(&homes, &legs.working_directory).await);
            let status_sink = legs.on_mcp_server_status.as_ref();
            mirror_claude_switch_offs(&homes, read, status_sink, request.account.read()).await;
            settings.keep_out_mcpjson_servers(&read.disabled_mcpjson_server_names);
            ClaudeToolServerSources::Persons {
                person_config: read.person_config.as_deref(),
            }
        }
    };
    let launch_held_rules = settings.hold_from_launch(legs, &start_permissions);
    settings.disable_all_hooks = matches!(request.visibility, ClaudeRunVisibility::Hidden { .. });
    // A fork's predecessor keeps running on the session's channel until the fork is adopted, which
    // binds the channel then, so a fork that fails leaves it on the predecessor's process.
    let binds_command_channel =
        !matches!(request.conversation, ClaudeConversationStart::Fork { .. });
    let mut arguments = compose_claude_arguments(&ClaudeArgumentsRequest {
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
        loads_settings_files: matches!(request.pre_approvals, ClaudePreApprovals::Kept),
        offers_tools: !matches!(
            request.visibility,
            ClaudeRunVisibility::Hidden {
                offers_tools: false
            }
        ),
    });
    crate::agent_list::restrict_lead(&mut arguments, legs);
    if !matches!(
        request.visibility,
        ClaudeRunVisibility::Hidden {
            offers_tools: false
        }
    ) {
        crate::session_pack::apply_pack(
            &sidekicks_std::mutex_lock::lock(&legs.skill_pack),
            &mut arguments,
            &mut settings,
        );
    }
    // Under an administrator's MCP file only the daemon's own server is fronted, and Claude Code
    // loads the organization's servers itself.
    let in_process_servers = spawn.in_process_servers.map_or_else(Vec::new, |servers| {
        if has_managed_mcp_file {
            vec![DAEMON_TOOL_SERVER_NAME.to_owned()]
        } else {
            servers.server_names()
        }
    });
    let process = launcher
        .start(
            ClaudeProcessLaunch {
                start: executable.start.clone(),
                arguments,
                settings: ClaudeLaunchSettings::Daemon(Box::new(settings)),
                project_tool_servers: persons_servers.and_then(|read| read.project_servers),
                environment: executable.environment.clone(),
                working_folder: legs.working_directory.clone(),
                provider_session_id: request.provider_session_id,
                account: request.account,
                token: None,
                telemetry_target: None,
            },
            request.listener,
            request.turn_holds,
        )
        .await?;
    if binds_command_channel
        && let Some(channel) = &legs.command_channel
        && let Some(pinned) = process.pinned_process()
    {
        channel.follow(pinned);
    }
    match configure(
        &process,
        legs.effort.as_ref(),
        legs.subagent_policy.as_ref(),
        spawn.agent_pack,
        in_process_servers,
        &ClaudeAddedFolderPlaces::of(&legs.working_folders, &legs.spawn_environment),
        |added_folders| {
            compose_claude_session_start_permissions(&spawn, request.pre_approvals, added_folders)
        },
    )
    .await
    {
        Ok((initialize_response, settings_readback)) => Ok(ClaudeBroughtUp {
            initialize: initialize_reply::read_claude_initialize_declaration(
                initialize_response.as_deref(),
            ),
            settings_readback,
            launch_held_rules,
            process,
        }),
        Err(error) => {
            process.terminate().await;
            Err(error)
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
) -> Result<ClaudeFlagSettings, ClaudeRulesError> {
    let legs = spawn.legs;
    compose_claude_start_permissions(
        &ClaudePermissionsRequest {
            credential_deny_paths: &legs.credential_deny_paths,
            memory_folders: &legs.memory_folders,
            working_folders: &legs.working_folders,
            session_rules: spawn.session_rules,
            path_rules: spawn.path_rules,
            background_work: &legs.background_work,
            added_folders,
        },
        legs.execution_posture.as_ref(),
        legs.command_channel.as_deref(),
        pre_approvals,
    )
}

// `initialize`, the model's default effort where the session asks for it, the settings readback,
// the session's rules and sandbox and the thinking display, in order: the readback names the
// folders the person's settings add, resolved in `places`, which the rules
// `compose_start_permissions` makes of them cover, and rules sent before any turn are replaced
// whole by each later send, where a launch value would stack under it.
async fn configure(
    process: &ClaudeCodeProcess,
    effort: Option<&RequestedEffort>,
    subagent_policy: Option<&SubagentPolicy>,
    agent_pack: &[PackAgent],
    in_process_servers: Vec<String>,
    places: &ClaudeAddedFolderPlaces<'_>,
    compose_start_permissions: impl FnOnce(
        &[ClaudeAddedFolder],
    ) -> Result<ClaudeFlagSettings, ClaudeRulesError>,
) -> Result<(Option<Box<RawValue>>, ClaudeSettingsReadback), ClaudeLaunchError> {
    let initialize = process
        .send_initialize(compose_claude_initialize_request(
            subagent_policy,
            agent_pack,
            in_process_servers,
        ))
        .await?;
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
    let settings = process
        .send_control_request(ClaudeControlRequest::GetSettings {})
        .await?;
    let settings_readback = read_settings_readback(settings.response.as_deref(), places)?;
    process
        .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
            settings: compose_start_permissions(&settings_readback.added_folders)?,
        })
        .await?;
    process
        .send_control_request(ClaudeControlRequest::SetMaxThinkingTokens {
            thinking_display: ClaudeThinkingDisplay::Summarized,
        })
        .await?;
    Ok((initialize.response, settings_readback))
}

// Fails as the folders the person's settings add cannot be read.
fn read_settings_readback(
    reply: Option<&RawValue>,
    places: &ClaudeAddedFolderPlaces<'_>,
) -> Result<ClaudeSettingsReadback, ClaudeAddedFoldersError> {
    let reply = ClaudeSettingsReply::read(reply);
    let effective = reply.effective.as_ref();
    // An `effective` naming no `advisorModel` resolves to no advisor.
    let resolved_advisor = effective.map_or(ClaudeSessionAdvisor::Unpicked, |effective| {
        ClaudeSessionAdvisor::of(effective.get("advisorModel").and_then(Value::as_str))
    });
    Ok(ClaudeSettingsReadback {
        settings_report: read_claude_settings_report(&reply),
        resolved_advisor,
        attached_advisor: read_claude_attached_advisor(&reply),
        ultracode: read_claude_ultracode(&reply),
        applied_effort: reply.applied_effort(),
        added_folders: read_claude_added_folders(&reply, places)?,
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
) -> Result<Option<Arc<dyn SpawnInProcessToolServers>>, ToolServerSecretError> {
    servers
        .map(|servers| {
            servers.open(ToolServerSpawn {
                session_id: legs.session_id,
                bridge: crate::agent_list::bridge_listing(legs),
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
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
    use sidekicks_platforms::{
        PathRules, ProgramStart, RUNS_COMMAND_WRAPPER, Spawner, StandInAnswer, StandInProgram,
        has_file_mode, real_path, this_process, write_stand_in_program,
    };
    use sidekicks_provider::account::registry::{
        PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY, ProviderAccountRegistry,
    };
    use sidekicks_provider::background_work::BackgroundWorkForms;
    use sidekicks_provider::bounded_poll::poll_until;
    use sidekicks_provider::command::channel::records::LineCapture;
    use sidekicks_provider::command::channel::test_support::link_command_helpers;
    use sidekicks_provider::command::running_set::unbound_running_command_sets;
    use sidekicks_provider::command::waiting_checks::SystemInputWaitReader;
    use sidekicks_provider::driver::child_records::UnrecordedChildren;
    use sidekicks_provider::driver::ports::DriverPorts;
    use sidekicks_provider::driver::test_registry::new_session_id;
    use sidekicks_provider::driver::test_registry::registered_test_accounts;
    use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountFolders};
    use sidekicks_provider::process_registry::ProviderProcessRegistry;
    use sidekicks_provider::run::posture::compose_execution_posture;
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
    use sidekicks_provider::spawned_version::{ResolvedProviderExecutable, start_resolved_build};
    use sidekicks_std::file::atomic_write::write_file_atomically;
    use sidekicks_std::port_registration::PortRegistration;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
    use tokio::runtime::Handle;

    use super::{
        ClaudeBringUpRequest, ClaudePreApprovals, ClaudeProcessAccount, ClaudeRunVisibility,
        ClaudeSessionSpawn, ClaudeSpawnBoundLegs, bring_up_claude_process,
    };
    use crate::DESCRIPTOR;
    use crate::delivery::commands::{ClaudeCommandChannels, ClaudeCommandPrograms};
    use crate::descriptor::find_claude_descriptor;
    use crate::session::process::{ClaudeProcessEnd, ClaudeProcessListener, ClaudeStreamFrame};
    use crate::session::scripted::driver::ScriptedDriver;
    use crate::session::transport::inbound::ClaudeInboundRequestEvent;
    use crate::spawn::arguments::ClaudeConversationStart;
    use crate::spawn::launch::ClaudeProcessLauncher;
    use crate::spawn::settings::ClaudeSessionAdvisor;
    use crate::spawn::settings::private_file::compose_claude_private_files_folder;

    struct NoSession;

    // A stand-in that records its arguments, says it has, then waits to be released and exits
    // without answering, its files still in place while it waits.
    const RECORDING_STAND_IN: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$RECORD/arguments"
: > "$RECORD/recorded"
while [ ! -e "$RECORD/release" ]; do sleep 0.05; done
"#;

    impl ClaudeProcessListener for NoSession {
        fn take_frame(&self, _frame: ClaudeStreamFrame) {}

        fn take_request(&self, _event: ClaudeInboundRequestEvent) {}

        fn take_exit(&self, _end: ClaudeProcessEnd) {}

        fn is_turn_ending(&self, _frame: &ClaudeStreamFrame) -> bool {
            true
        }
    }

    // A fork whose process fails before its adoption leaves the session's command channel on its
    // predecessor's process, whose commands still run. Killed by a fork's bring-up that follows
    // the channel itself.
    #[tokio::test]
    async fn a_fork_that_fails_before_adoption_leaves_the_channel_on_its_predecessor() {
        if !RUNS_COMMAND_WRAPPER {
            return;
        }
        let folder = tempfile::tempdir().expect("a test folder");
        let (wrapper_program, askpass_program) = link_command_helpers(folder.path());
        let spawner = Spawner::new(Handle::current()).expect("a spawner");
        let command_output = Arc::new(PortRegistration::new("running commands"));
        command_output
            .register(unbound_running_command_sets())
            .expect("the running commands register once");
        let channels = ClaudeCommandChannels::new(
            folder.path(),
            ClaudeCommandPrograms {
                wrapper_program,
                askpass_program,
            },
            Arc::new(ProcessTableReader::for_this_program().expect("the reader builds")),
            Arc::new(SystemInputWaitReader {
                spawner: spawner.clone(),
            }),
            command_output,
            LineCapture {
                capture: Arc::new(PortRegistration::new("command capture")),
                noted_calls: None,
            },
        );
        let session_id = new_session_id();
        let opened = channels
            .open(session_id)
            .await
            .expect("the channel opens")
            .expect("the wrapper has a channel");
        let channel = Arc::clone(opened.channel());
        let predecessor = this_process();
        let predecessor_id = predecessor.id();
        channel.follow(predecessor);
        let program = write_stand_in_program(
            folder.path(),
            "claude-stand-in",
            &StandInProgram {
                answers_by_argument: Vec::new(),
                otherwise: StandInAnswer {
                    standard_output: String::new(),
                    exit_code: 0,
                    argument_record: None,
                    ..StandInAnswer::default()
                },
                first_call_wait: None,
            },
        )
        .expect("the stand-in is written");
        let executable = ResolvedProviderExecutable {
            requested_command: "claude".to_owned(),
            resolved_executable_path: program.clone(),
            start: start_resolved_build(&program, &[]).expect("the stand-in can start"),
            environment: Vec::new(),
        };
        let legs = ClaudeSpawnBoundLegs {
            skill_pack: Arc::default(),
            agent: None,
            agent_settings: None,
            session_id,
            model: "opus".to_owned(),
            effort: None,
            execution_posture: None,
            working_directory: folder.path().to_owned(),
            git_common_folder: None,
            callback_tools: None,
            subagent_policy: None,
            auto_compact_percent: None,
            language: None,
            tool_servers: Vec::new(),
            output_schema: None,
            on_callback_tool_call: None,
            on_mcp_server_status: None,
            credential_deny_paths: Vec::new(),
            memory_folders: Vec::new(),
            working_folders: Vec::new(),
            background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
            spawn_environment: Vec::new(),
            advisor: ClaudeSessionAdvisor::Unpicked,
            output_style: None,
            auto_memory: None,
            command_channel: Some(Arc::clone(&channel)),
            can_ask_for_credentials: true,
            continues_interrupted_turn: false,
        };
        let launcher = ClaudeProcessLauncher::new(
            spawner,
            Arc::new(UnrecordedChildren),
            Arc::new(ProviderProcessRegistry::default()),
            registered_test_accounts(CurrentProviderAccount::NoneRegistered),
            Arc::new(PortRegistration::new("telemetry target")),
            DriverPorts::new().raw_provider_messages,
            folder.path(),
        );

        let brought_up = bring_up_claude_process(
            &launcher,
            &executable,
            ClaudeBringUpRequest {
                spawn: ClaudeSessionSpawn {
                    agent_pack: &[],
                    legs: &legs,
                    session_rules: &[],
                    step_bound: None,
                    in_process_servers: None,
                    path_rules: PathRules::NATIVE,
                    config_sources: None,
                },
                provider_session_id: "fork".to_owned(),
                account: ClaudeProcessAccount::new(Some(test_provider_account_id())),
                conversation: ClaudeConversationStart::Fork {
                    resume_handle: "predecessor".to_owned(),
                    forked_provider_session_id: "fork".to_owned(),
                    resume_at_message_uuid: "message".to_owned(),
                    dropped_turn_prompt_uuid: "prompt".to_owned(),
                },
                listener: Arc::new(NoSession),
                turn_holds: None,
                permission_mode: None,
                messaging_socket: None,
                pre_approvals: ClaudePreApprovals::Kept,
                visibility: ClaudeRunVisibility::Seen,
            },
        )
        .await;

        assert!(brought_up.is_err(), "a process that answers nothing fails");
        assert_eq!(channel.bound_process_id(), Some(predecessor_id));
        channels
            .close(session_id)
            .await
            .expect("the channel closes");
    }

    // Killed by the strict flag left on, by the person's config or the project's own servers not
    // handed over or handed in the wrong order, by the person's switch-offs not mirrored into the
    // process's own home or merged with its list, by another home's switch-offs written over, by
    // a `.mcp.json` name of any source left out of the keep-outs, by the project's servers on the
    // command line, and by their file left readable to others or left after the process. A process
    // that continues an interrupted turn starts it before `initialize` answers: killed by its deny
    // rules or sandbox left off its launch settings, by an allow rule put on, or by either put on a
    // fresh process's, whose rules a later send could then never take back. Killed too by a sandbox
    // held writable past the git folder, and by every stdio server let in at Sandboxed or kept out
    // below it.
    #[rstest]
    #[case::fresh(PermissionLevel::Sandboxed, false)]
    #[case::continuing_a_turn(PermissionLevel::Sandboxed, true)]
    #[case::reviewed(PermissionLevel::Reviewed, false)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_process_starts_with_the_persons_servers_less_every_switched_off_one(
        #[case] level: PermissionLevel,
        #[case] continues_interrupted_turn: bool,
    ) {
        let fixture = ScriptedDriver::new();
        let sources = &fixture.driver.sources;
        let root = fixture.folder.path();
        std::fs::create_dir_all(fixture.work.join(".git")).expect("the project's git folder");
        let git_folder =
            FilesystemPath::new(fixture.work.join(".git").to_string_lossy().into_owned())
                .expect("the git folder is a path");
        let project_key = real_path(&fixture.work)
            .expect("the working folder resolves")
            .to_string_lossy()
            .into_owned();
        let project_servers =
            json!({"local-docs": {"command": "docs", "env": {"TOKEN": "s3cret"}}});
        let write_json = |path: &Path, value: &Value| {
            std::fs::create_dir_all(path.parent().expect("a file has a folder"))
                .expect("the folder is made");
            std::fs::write(path, value.to_string()).expect("the file is written");
        };
        let person_config = fixture.home.join(".claude.json");
        write_json(
            &person_config,
            &json!({
                "mcpServers": {"user-docs": {"command": "docs"}},
                "projects": {&project_key: {
                    "mcpServers": project_servers.clone(),
                    "disabledMcpServers": ["person-off", "claude.ai Claude Docs"],
                    "disabledMcpjsonServers": ["person-legacy-json-off"],
                }},
            }),
        );
        let account_folders = |name: &str| ProviderAccountFolders {
            configuration_folder: root.join(name).join("home"),
            credential_store_folder: root.join(name).join("store"),
        };
        let writer = Arc::new(
            DatabaseWriter::open(fixture.database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens its database"),
        );
        let connection = fixture.database.reader();
        for name in ["own", "other"] {
            let folders = account_folders(name);
            write_json(
                &folders.configuration_folder.join(".claude.json"),
                &json!({"projects": {&project_key: {
                    "disabledMcpServers": [format!("{name}-off")],
                }}}),
            );
            let account = ProviderAccountId::new(format!("account-{name}")).expect("an account id");
            connection
                .execute(
                    "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
                       billing_mode, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'subscription', '2026-01-01T00:00:00.000Z',
                       '2026-01-01T00:00:00.000Z')",
                    rusqlite::params![
                        account.as_str(),
                        DESCRIPTOR.id,
                        folders.configuration_folder.to_string_lossy()
                    ],
                )
                .expect("the account is registered");
            fixture.accounts.register(account, folders, None);
        }
        fixture
            .services
            .ports
            .provider_account_registry
            .register(Arc::new(ProviderAccountRegistry::new(
                Arc::new(DatabaseReadPool::new(
                    fixture.database.path(),
                    PROVIDER_ACCOUNT_REGISTRY_STATEMENT_CAPACITY,
                )),
                writer,
                root.join("data"),
                Arc::new(find_claude_descriptor),
            )))
            .expect("the registry registers once");
        let spawn_environment = sources
            .account_process_environment(&account_folders("own"), &[], &[])
            .expect("the own account's environment composes");
        let record = tempfile::tempdir().expect("a record folder");
        let program = record.path().join("claude-stand-in");
        write_file_atomically(&program, RECORDING_STAND_IN, 0o755)
            .await
            .expect("the stand-in is written");
        let executable = ResolvedProviderExecutable {
            requested_command: "claude".to_owned(),
            resolved_executable_path: program.clone(),
            start: ProgramStart {
                program,
                leading_arguments: Vec::new(),
            },
            environment: vec![
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                (
                    "RECORD".to_owned(),
                    record.path().to_string_lossy().into_owned(),
                ),
            ],
        };
        let legs = ClaudeSpawnBoundLegs {
            skill_pack: Arc::default(),
            agent: None,
            agent_settings: None,
            session_id: new_session_id(),
            model: "opus".to_owned(),
            effort: None,
            execution_posture: Some(compose_execution_posture(level, Some(git_folder.clone()))),
            working_directory: fixture.work.clone(),
            git_common_folder: Some(fixture.work.join(".git")),
            callback_tools: None,
            subagent_policy: None,
            auto_compact_percent: None,
            language: None,
            tool_servers: Vec::new(),
            output_schema: None,
            on_callback_tool_call: None,
            on_mcp_server_status: None,
            credential_deny_paths: Vec::new(),
            memory_folders: Vec::new(),
            working_folders: Vec::new(),
            background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
            spawn_environment,
            advisor: ClaudeSessionAdvisor::Unpicked,
            output_style: None,
            auto_memory: None,
            command_channel: None,
            can_ask_for_credentials: true,
            continues_interrupted_turn,
        };
        let data_folder = tempfile::tempdir().expect("a data folder");
        let launcher = ClaudeProcessLauncher::new(
            Spawner::new(Handle::current()).expect("a spawner"),
            Arc::new(UnrecordedChildren),
            Arc::new(ProviderProcessRegistry::default()),
            registered_test_accounts(CurrentProviderAccount::NoneRegistered),
            Arc::new(PortRegistration::new("telemetry target")),
            DriverPorts::new().raw_provider_messages,
            data_folder.path(),
        );

        let bring_up = bring_up_claude_process(
            &launcher,
            &executable,
            ClaudeBringUpRequest {
                spawn: ClaudeSessionSpawn {
                    agent_pack: &[],
                    legs: &legs,
                    session_rules: &[],
                    step_bound: None,
                    in_process_servers: None,
                    path_rules: PathRules::NATIVE,
                    config_sources: Some(sources.as_ref()),
                },
                provider_session_id: "conversation".to_owned(),
                account: ClaudeProcessAccount::new(Some(test_provider_account_id())),
                conversation: ClaudeConversationStart::New {
                    provider_session_id: "conversation".to_owned(),
                },
                listener: Arc::new(NoSession),
                turn_holds: None,
                permission_mode: None,
                messaging_socket: None,
                pre_approvals: ClaudePreApprovals::Kept,
                visibility: ClaudeRunVisibility::Seen,
            },
        );
        let recorded = record.path().join("recorded");
        let (brought_up, servers_file) = tokio::join!(bring_up, async {
            poll_until(|| recorded.exists(), |is_recorded| *is_recorded).await;
            let arguments = std::fs::read_to_string(record.path().join("arguments"))
                .expect("the stand-in recorded its arguments");
            let arguments: Vec<&str> = arguments.lines().collect();
            assert!(!arguments.contains(&"--strict-mcp-config"), "{arguments:?}");
            assert!(!arguments.iter().any(|argument| argument.contains("s3cret")));
            let files: Vec<&str> = (arguments.windows(2))
                .filter(|pair| pair[0] == "--mcp-config" || pair[0] == "--settings")
                .map(|pair| pair[1])
                .collect();
            let [person, servers, settings] = files.as_slice() else {
                panic!("the person's config, the project's servers, then the settings: {files:?}");
            };
            assert_eq!(Path::new(person), person_config);
            let servers = Path::new(servers).to_path_buf();
            assert_eq!(
                servers.parent(),
                Some(compose_claude_private_files_folder(data_folder.path()).as_path())
            );
            assert!(
                has_file_mode(&servers, 0o600).expect("the servers file is there while it runs"),
                "the project's servers are private to the daemon's user"
            );
            let read = |path: &Path| -> Value {
                serde_json::from_slice(&std::fs::read(path).expect("the file reads"))
                    .expect("the file holds JSON")
            };
            assert_eq!(read(&servers), json!({"mcpServers": project_servers}));
            let settings = read(Path::new(settings));
            let switch_offs = |name: &str| {
                read(
                    &account_folders(name)
                        .configuration_folder
                        .join(".claude.json"),
                )["projects"][&project_key]["disabledMcpServers"]
                    .clone()
            };
            assert_eq!(
                switch_offs("own"),
                json!(["person-off", "claude.ai Claude Docs"])
            );
            assert_eq!(switch_offs("other"), json!(["other-off"]));
            assert_eq!(
                settings["disabledMcpjsonServers"],
                json!(["person-legacy-json-off"])
            );
            let allowed = settings.get("allowedMcpServers");
            if level == PermissionLevel::Sandboxed {
                assert_eq!(allowed, Some(&json!([{"serverUrl": "*"}])));
            } else {
                assert_eq!(allowed, None);
            }
            if continues_interrupted_turn {
                assert_eq!(settings["permissions"]["allow"], json!([]));
                assert_ne!(settings["permissions"]["deny"], json!([]));
                assert_eq!(settings["sandbox"]["enabled"], json!(true));
                assert_eq!(
                    settings["sandbox"]["filesystem"]["allowWrite"],
                    json!([git_folder.as_str()])
                );
            } else {
                assert_eq!(settings.get("permissions"), None);
                assert_eq!(settings.get("sandbox"), None);
            }
            std::fs::write(record.path().join("release"), "").expect("the stand-in is released");
            servers
        });

        assert!(brought_up.is_err(), "a process that answers nothing fails");
        poll_until(|| servers_file.exists(), |is_there| !*is_there).await;
    }
}
