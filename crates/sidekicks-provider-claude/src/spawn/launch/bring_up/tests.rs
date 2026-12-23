//! A real process launch through initialization and adoption.

use std::path::Path;
use std::sync::Arc;

use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::{
    PathRules, ProgramStart, Spawner, StandInAnswer, StandInProgram, has_file_mode, real_path,
    this_process, write_stand_in_program,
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
use sidekicks_provider::driver::mcp_server::status::{
    McpServerStatusEmission, McpServerStatusSink,
};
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

impl McpServerStatusSink for NoSession {
    fn report_status(&self, _emission: McpServerStatusEmission) {}

    fn end_leg(&self) {}
}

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
        .open(session_id, None)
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
        guest: None,
        requested_command: "claude".to_owned(),
        resolved_executable_path: program.clone(),
        start: start_resolved_build(&program, &[]).expect("the stand-in can start"),
        environment: Vec::new(),
    };
    let legs = ClaudeSpawnBoundLegs {
        guest: None,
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
        language: None,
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
    let git_folder = FilesystemPath::new(fixture.work.join(".git").to_string_lossy().into_owned())
        .expect("the git folder is a path");
    let project_key = real_path(&fixture.work)
        .expect("the working folder resolves")
        .to_string_lossy()
        .into_owned();
    let project_servers = json!({"local-docs": {"command": "docs", "env": {"TOKEN": "s3cret"}}});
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
        guest: None,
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
        guest: None,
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
        tool_servers: Vec::new(),
        output_schema: None,
        on_callback_tool_call: None,
        on_mcp_server_status: Some(Arc::new(NoSession)),
        credential_deny_paths: Vec::new(),
        memory_folders: Vec::new(),
        working_folders: Vec::new(),
        background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
        spawn_environment,
        advisor: ClaudeSessionAdvisor::Unpicked,
        language: None,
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
