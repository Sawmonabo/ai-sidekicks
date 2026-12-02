//! A session's process brought up: the command line composed from its legs, the process started
//! with its reader running, then `initialize` with the daemon's hooks and in-process tool
//! servers, the summarized thinking display and the settings readback, any failure ending the
//! process and failing the spawn, since nothing runs on a half-set process.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;

use crate::driver::callback_tool::CallbackToolDispatcher;
use crate::driver::claude::DESCRIPTOR;
use crate::driver::claude::hooks::registration::compose_claude_initialize_request;
use crate::driver::claude::mcp::organization::has_readable_managed_mcp_file;
use crate::driver::claude::session::answered_commands::{
    ClaudeAttachedAdvisor, read_claude_attached_advisor,
};
use crate::driver::claude::session::errors::ClaudeSessionError;
use crate::driver::claude::session::ignored_settings::{
    ClaudeSettingsReport, read_claude_settings_report,
};
use crate::driver::claude::session::memory::CLAUDE_AUTO_MEMORY_SETTING;
use crate::driver::claude::session::permission_level::claude_permission_mode_for;
use crate::driver::claude::session::process::account::ClaudeProcessAccount;
use crate::driver::claude::session::process::{
    ClaudeCodeProcess, ClaudeProcessLaunch, ClaudeProcessListener, ClaudeTurnHolds,
};
use crate::driver::claude::session::rules::ClaudeRulesError;
use crate::driver::claude::session::transport::channel::ClaudeProcessChannel;
use crate::driver::claude::session::transport::control::{
    ClaudeControlRequest, ClaudePermissionMode, ClaudeSettingsReply, ClaudeThinkingDisplay,
};
use crate::driver::claude::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::driver::claude::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::driver::claude::session::ultracode::{ClaudeUltracodeReading, read_claude_ultracode};
use crate::driver::claude::spawn::arguments::{
    ClaudeArgumentsRequest, ClaudeConversationStart, compose_claude_arguments,
};
use crate::driver::claude::spawn::launch::{
    ClaudeLaunchError, ClaudeProcessLauncher, initialize_reply,
};
use crate::driver::claude::spawn::settings::{
    ClaudePermissionsRequest, ClaudePreApprovals, ClaudeSessionAdvisor, ClaudeSpawnSettings,
    compose_claude_spawn_settings,
};
use crate::driver::session_control::SubagentPolicy;
use crate::port::in_process_tool_servers::{
    InProcessToolServers, SpawnInProcessToolServers, ToolServerSecretError,
};
use crate::port::tool_server_route::{ToolServerConversation, ToolServerSpawn};
use crate::spawned_version::ResolvedProviderExecutable;
use crate::tool_server_name::DAEMON_TOOL_SERVER_NAME;

/// What every process of one session is spawned from.
pub(crate) struct ClaudeSessionSpawn<'a> {
    /// The legs the process starts with.
    pub(crate) legs: &'a ClaudeSpawnBoundLegs,
    /// The session's own standing rules, carried in its `--settings`.
    pub(crate) session_rules: &'a [ProviderAskRule],
    /// The session's step bound, `None` where it sets none.
    pub(crate) step_bound: Option<u32>,
    /// The daemon's in-process tool servers the spawn opened; `None` for a spawn that reaches
    /// none.
    pub(crate) in_process_servers: Option<&'a Arc<dyn SpawnInProcessToolServers>>,
    /// How the place the process runs in spells paths.
    pub(crate) path_rules: PathRules,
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
}

/// What a `get_settings` reply says the process runs with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeSettingsReadback {
    /// The settings Claude Code dropped, and the source whose retention is in force.
    pub(crate) settings_report: ClaudeSettingsReport,
    /// The effective `autoMemoryEnabled`, where the reply carries a boolean.
    pub(crate) auto_memory_enabled: Option<bool>,
    /// The advisor Claude Code says it attaches.
    pub(crate) attached_advisor: ClaudeAttachedAdvisor,
    /// The effective `advisorModel`, `Unpicked` where the reply carries no effective settings.
    pub(crate) resolved_advisor: ClaudeSessionAdvisor,
    /// Ultracode's state, where the build reports it.
    pub(crate) ultracode: Option<ClaudeUltracodeReading>,
}

/// A process brought up, with what it declared.
pub(crate) struct ClaudeBroughtUp {
    /// The process.
    pub(crate) process: Arc<ClaudeCodeProcess>,
    /// What its `initialize` reply declared.
    pub(crate) initialize: ClaudeInitializeDeclaration,
    /// What its settings read back.
    pub(crate) settings_readback: ClaudeSettingsReadback,
}

/// Brings one session process up on `executable`, the build resolved at this spawn, so a relaunch
/// runs whatever the command names now, in the request's mode where given and else its level's
/// own. Fails with the settings' composition error, the start's error, or a request's failure or
/// refusal, the process then terminated.
pub(crate) async fn bring_up_claude_process(
    launcher: &ClaudeProcessLauncher,
    executable: &ResolvedProviderExecutable,
    request: ClaudeBringUpRequest<'_>,
) -> Result<ClaudeBroughtUp, ClaudeLaunchError> {
    let spawn = request.spawn;
    let legs = spawn.legs;
    let settings = compose_claude_session_settings(&spawn, request.pre_approvals)?;
    let has_managed_mcp_file =
        has_readable_managed_mcp_file(DESCRIPTOR.managed_settings_folder().as_deref()).await;
    // A fork's predecessor keeps running on the session's channel until the fork is adopted, which
    // binds the channel then, so a fork that fails leaves it on the predecessor's process.
    let binds_command_channel =
        !matches!(request.conversation, ClaudeConversationStart::Fork { .. });
    let arguments = compose_claude_arguments(&ClaudeArgumentsRequest {
        model: &legs.model,
        permission_mode: claude_spawn_permission_mode(
            request.permission_mode,
            legs.execution_posture.as_ref(),
        ),
        output_schema: legs.output_schema.as_ref(),
        subagent_policy: legs.subagent_policy.as_ref(),
        step_bound: spawn.step_bound,
        has_managed_mcp_file,
        conversation: request.conversation,
        messaging_socket: request.messaging_socket,
        loads_settings_files: matches!(request.pre_approvals, ClaudePreApprovals::Kept),
    });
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
                settings,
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
    if binds_command_channel && let Some(channel) = &legs.command_channel {
        channel.follow(process.identity().process_id);
    }
    match configure(&process, legs.subagent_policy.as_ref(), in_process_servers).await {
        Ok((initialize_response, settings_readback)) => Ok(ClaudeBroughtUp {
            initialize: initialize_reply::read_claude_initialize_declaration(
                initialize_response.as_deref(),
            ),
            settings_readback,
            process,
        }),
        Err(error) => {
            process.terminate().await;
            Err(error.into())
        }
    }
}

/// The `--settings` document a process of `spawn`'s session starts with, from its legs and the
/// session's own rules, pre-approved what `pre_approvals` keeps. Fails as the session's own rules
/// fail to compose.
pub(crate) fn compose_claude_session_settings(
    spawn: &ClaudeSessionSpawn<'_>,
    pre_approvals: ClaudePreApprovals<'_>,
) -> Result<ClaudeSpawnSettings, ClaudeRulesError> {
    let legs = spawn.legs;
    compose_claude_spawn_settings(
        &ClaudePermissionsRequest {
            credential_deny_paths: &legs.credential_deny_paths,
            memory_folders: &legs.memory_folders,
            session_rules: spawn.session_rules,
            path_rules: spawn.path_rules,
            background_work: &legs.background_work,
        },
        legs.execution_posture.as_ref(),
        &legs.advisor,
        legs.output_style.as_deref(),
        legs.command_channel.as_deref(),
        legs.can_ask_for_credentials,
        pre_approvals,
    )
}

// `initialize`, the thinking display and the settings readback, in order.
async fn configure(
    process: &ClaudeCodeProcess,
    subagent_policy: Option<&SubagentPolicy>,
    in_process_servers: Vec<String>,
) -> Result<(Option<Box<RawValue>>, ClaudeSettingsReadback), ClaudeSessionError> {
    let initialize = process
        .send_initialize(compose_claude_initialize_request(
            subagent_policy,
            in_process_servers,
        ))
        .await?;
    process
        .send_control_request(ClaudeControlRequest::SetMaxThinkingTokens {
            thinking_display: ClaudeThinkingDisplay::Summarized,
        })
        .await?;
    let settings = process
        .send_control_request(ClaudeControlRequest::GetSettings {})
        .await?;
    Ok((
        initialize.response,
        read_settings_readback(settings.response.as_deref()),
    ))
}

fn read_settings_readback(reply: Option<&RawValue>) -> ClaudeSettingsReadback {
    let reply = ClaudeSettingsReply::read(reply);
    let effective = reply.effective.as_ref();
    let auto_memory_enabled = effective.and_then(|effective| {
        effective
            .get(CLAUDE_AUTO_MEMORY_SETTING)
            .and_then(Value::as_bool)
    });
    // An `effective` naming no `advisorModel` resolves to no advisor.
    let resolved_advisor = effective.map_or(ClaudeSessionAdvisor::Unpicked, |effective| {
        ClaudeSessionAdvisor::of(effective.get("advisorModel").and_then(Value::as_str))
    });
    ClaudeSettingsReadback {
        settings_report: read_claude_settings_report(&reply),
        auto_memory_enabled,
        resolved_advisor,
        attached_advisor: read_claude_attached_advisor(&reply),
        ultracode: read_claude_ultracode(&reply),
    }
}

/// Opens `servers`, the daemon's in-process tool servers once registered, for one spawn of
/// `session_id`'s `conversation`, its calls answered by `dispatcher`; `None` while none are
/// registered. Fails when the spawn's secret cannot be minted.
pub(crate) fn open_claude_tool_servers(
    servers: Option<&Arc<dyn InProcessToolServers>>,
    session_id: SessionId,
    conversation: ToolServerConversation,
    dispatcher: &CallbackToolDispatcher,
) -> Result<Option<Arc<dyn SpawnInProcessToolServers>>, ToolServerSecretError> {
    servers
        .map(|servers| {
            servers.open(ToolServerSpawn {
                session_id,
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
    use std::sync::Arc;

    use rstest::rstest;
    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::session::controls::methods::PermissionLevel;
    use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
    use sidekicks_platforms::{
        PathRules, ProgramStart, Spawner, StandInAnswer, StandInProgram, write_stand_in_program,
    };
    use sidekicks_std::port_registration::PortRegistration;
    use tokio::runtime::Handle;

    use super::{
        ClaudeBringUpRequest, ClaudePermissionMode, ClaudePreApprovals, ClaudeProcessAccount,
        ClaudeSessionSpawn, ClaudeSpawnBoundLegs, bring_up_claude_process,
        claude_spawn_permission_mode,
    };
    use crate::background_work::BackgroundWorkForms;
    use crate::command::channel::records::LineCapture;
    use crate::command::running_set::unbound_running_command_sets;
    use crate::command::waiting_checks::SystemInputWaitReader;
    use crate::driver::CurrentProviderAccount;
    use crate::driver::PROVIDERS;
    use crate::driver::child_records::UnrecordedChildren;
    use crate::driver::claude::delivery::commands::{ClaudeCommandChannels, ClaudeCommandPrograms};
    use crate::driver::claude::session::process::{
        ClaudeProcessEnd, ClaudeProcessListener, ClaudeStreamFrame,
    };
    use crate::driver::claude::session::transport::inbound::ClaudeInboundRequestEvent;
    use crate::driver::claude::spawn::arguments::ClaudeConversationStart;
    use crate::driver::claude::spawn::launch::ClaudeProcessLauncher;
    use crate::driver::claude::spawn::settings::ClaudeSessionAdvisor;
    use crate::driver::ports::DriverPorts;
    use crate::driver::test_registry::new_session_id;
    use crate::driver::test_registry::registered_test_accounts;
    use crate::process_registry::ProviderProcessRegistry;
    use crate::run::posture::compose_execution_posture;
    use crate::runtime_binding::test_store::test_provider_account_id;
    use crate::spawned_version::ResolvedProviderExecutable;

    // Killed by a path that hard-codes `Default`, which starts every level in Read-only's mode,
    // and by one that ignores the requested mode, which drops a stored Plan at the start.
    #[rstest]
    #[case::none(None, ClaudePermissionMode::Default)]
    #[case::readonly(Some(PermissionLevel::Readonly), ClaudePermissionMode::Default)]
    #[case::ask(Some(PermissionLevel::Ask), ClaudePermissionMode::AcceptEdits)]
    #[case::reviewed(Some(PermissionLevel::Reviewed), ClaudePermissionMode::Auto)]
    #[case::sandboxed(Some(PermissionLevel::Sandboxed), ClaudePermissionMode::DontAsk)]
    #[case::yolo(Some(PermissionLevel::Yolo), ClaudePermissionMode::BypassPermissions)]
    fn a_process_starts_in_the_requested_mode_else_its_levels_own(
        #[case] level: Option<PermissionLevel>,
        #[case] levels_own: ClaudePermissionMode,
        #[values(None, Some(ClaudePermissionMode::Plan))] requested: Option<ClaudePermissionMode>,
    ) {
        let posture = level.map(|level| {
            compose_execution_posture(
                level,
                FilesystemPath::new("/".to_owned()).expect("the root is a path"),
            )
        });

        assert_eq!(
            claude_spawn_permission_mode(requested, posture.as_ref()),
            requested.unwrap_or(levels_own)
        );
    }

    struct NoSession;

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
        let folder = tempfile::tempdir().expect("a test folder");
        let spawner = Spawner::new(Handle::current()).expect("a spawner");
        let command_output = Arc::new(PortRegistration::new("running commands"));
        command_output
            .register(unbound_running_command_sets())
            .expect("the running commands register once");
        let channels = ClaudeCommandChannels::new(
            folder.path(),
            ClaudeCommandPrograms {
                wrapper_program: folder.path().join("wrapper"),
                askpass_program: folder.path().join("askpass"),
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
        let Some(opened) = channels.open(session_id).await.expect("the channel opens") else {
            // A system that runs no command wrapper opens no channel to keep.
            return;
        };
        let channel = Arc::clone(opened.channel());
        let predecessor = std::process::id();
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
            start: ProgramStart {
                program,
                leading_arguments: Vec::new(),
            },
            environment: Vec::new(),
        };
        let legs = ClaudeSpawnBoundLegs {
            session_id,
            model: "opus".to_owned(),
            execution_posture: None,
            working_directory: folder.path().to_owned(),
            callback_tools: None,
            subagent_policy: None,
            tool_servers: Vec::new(),
            output_schema: None,
            on_callback_tool_call: None,
            on_mcp_server_status: None,
            credential_deny_paths: Vec::new(),
            memory_folders: Vec::new(),
            background_work: Arc::new(BackgroundWorkForms::of_providers(PROVIDERS)),
            spawn_environment: Vec::new(),
            advisor: ClaudeSessionAdvisor::Unpicked,
            output_style: None,
            command_channel: Some(Arc::clone(&channel)),
            can_ask_for_credentials: true,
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
                    legs: &legs,
                    session_rules: &[],
                    step_bound: None,
                    in_process_servers: None,
                    path_rules: PathRules::NATIVE,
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
            },
        )
        .await;

        assert!(brought_up.is_err(), "a process that answers nothing fails");
        assert_eq!(channel.bound_process_id(), Some(predecessor));
        channels
            .close(session_id)
            .await
            .expect("the channel closes");
    }
}
