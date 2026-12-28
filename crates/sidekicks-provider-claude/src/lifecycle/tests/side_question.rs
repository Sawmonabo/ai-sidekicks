//! Another session's ask on Claude Code: the copy that answers it asks no one, holds none of the
//! daemon's tool servers, loads none of the person's settings files and carries their deny rules,
//! while the person's own side question keeps the session's reach.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::json;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{PathRules, ProgramStart, Spawner};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_control::{
    AskSideQuestionParams, ResumeSessionParams, SideQuestionPurpose,
};
use sidekicks_provider::driver::test_registry::{new_session_id, registered_test_accounts};
use sidekicks_provider::driver::{CurrentProviderAccount, ProviderAccountFolders};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::port::in_process_tool_servers::{
    InProcessToolServerError, InProcessToolServerOutbound, InProcessToolServers,
    SpawnInProcessToolServers, ToolServerSecretError,
};
use sidekicks_provider::port::tool_server_route::ToolServerSpawn;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::port_registration::PortRegistration;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::session_controls::{FULL_MODEL_ID, one_turn_outcome, one_turn_reply};
use crate::DESCRIPTOR;
use crate::session::conversation_home::claude_conversation_home_metadata;
use crate::session::scripted::binding_id;
use crate::session::scripted::driver::{ScriptedDriver, resume_params};
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::bring_up::{ClaudeRunVisibility, ClaudeSessionSpawn};
use crate::spawn::launch::one_turn::{ClaudeOneTurnRequest, run_claude_one_turn};
use crate::spawn::settings::{ClaudePreApprovals, ClaudeSessionAdvisor};

// The deny rule the person keeps in their own settings file.
const PERSON_DENY_RULE: &str = "Read(./secrets/**)";

// The allow rule the person keeps beside it, which pre-approves every write.
const PERSON_ALLOW_RULE: &str = "Write";

// The daemon's in-process tool servers, opened and named but never called.
struct NamedServers;

impl InProcessToolServers for NamedServers {
    fn open(
        &self,
        _spawn: ToolServerSpawn,
    ) -> Result<Arc<dyn SpawnInProcessToolServers>, ToolServerSecretError> {
        Ok(Arc::new(Self))
    }
}

impl SpawnInProcessToolServers for NamedServers {
    fn refresh_browser_tools(&self) {}
    fn front(
        &self,
        _servers: Vec<sidekicks_provider::port::tool_server_route::FrontedServer>,
    ) -> BoxFuture<
        '_,
        Result<(), sidekicks_provider::port::in_process_tool_servers::ToolServerSecretError>,
    > {
        async { Ok(()) }.boxed()
    }
    fn connection(
        &self,
        _name: &str,
    ) -> Option<Arc<dyn sidekicks_provider::port::tool_server_route::FrontedConnection>> {
        None
    }
    fn server_names(&self) -> Vec<String> {
        vec!["sidekicks".to_owned()]
    }

    fn handle(
        &self,
        server_name: String,
        _message: Box<RawValue>,
        _opening: Option<sidekicks_provider::port::in_process_tool_servers::InProcessOpening>,
        _outbound: Arc<dyn InProcessToolServerOutbound>,
    ) -> BoxFuture<'static, Result<Option<Box<RawValue>>, InProcessToolServerError>> {
        async move { Err(InProcessToolServerError::ServerNotFound { server_name }) }.boxed()
    }
}

// Killed by a session ask's copy that keeps the daemon's tool servers or the person's settings
// files, runs in plan mode rather than asking no one, drops the person's deny rules or carries
// their allow rule, or tells the asked session of the ask; by a person's copy locked down; and by
// a person's copy holding the daemon's tool servers, whose calls would run on no run.
#[tokio::test(start_paused = true)]
async fn a_session_asks_copy_is_locked_down_and_the_persons_holds_no_tool_server() {
    let fixture = ScriptedDriver::new();
    fixture
        .services
        .ports
        .in_process_tool_servers
        .register(Arc::new(NamedServers))
        .expect("the tool servers register once");
    // Each copy at rest reads the build's catalog once.
    for _ in 0..2 {
        fixture.starts.script_catalog(json!({"models": [
            {"value": "opus", "displayName": "Opus", "resolvedModel": FULL_MODEL_ID},
        ]}));
    }
    fixture
        .starts
        .script_one_turn(one_turn_outcome(one_turn_reply("for the person"), None));
    fixture
        .starts
        .script_one_turn(one_turn_outcome(one_turn_reply("for the session"), None));
    let original = ProviderAccountId::new("original".to_owned()).expect("an account id");
    let conversation_home = fixture
        .register_account(original, None)
        .configuration_folder;
    // The person's own settings, which the account's home holds only a copy of.
    let person_folder = fixture.folder.path().join("home").join(".claude");
    std::fs::create_dir_all(&person_folder).expect("the person's folder is made");
    std::fs::write(
        person_folder.join("settings.json"),
        json!({"permissions": {"allow": [PERSON_ALLOW_RULE], "deny": [PERSON_DENY_RULE]}})
            .to_string(),
    )
    .expect("the person's settings are written");
    let session_id = new_session_id();
    let ask = |purpose| AskSideQuestionParams {
        session_id,
        purpose,
        binding_id: binding_id("lead"),
        side_question_id: SideQuestionId::try_from(mint_uuid_v7()).expect("a UUID is an id"),
        question: "Why?".to_owned(),
        resume: Some(ResumeSessionParams {
            runtime_metadata: claude_conversation_home_metadata(&conversation_home),
            ..resume_params(session_id)
        }),
    };

    let for_person = fixture
        .driver
        .ask_side_question(ask(SideQuestionPurpose::Person))
        .await
        .expect("the person's question is answered");
    let for_session = fixture
        .driver
        .ask_side_question(ask(SideQuestionPurpose::SessionAsk))
        .await
        .expect("the session's ask is answered");

    let texts = [for_person, for_session].map(|answer| answer.map(FreeFormText::into_string));
    assert_eq!(
        texts,
        [
            Some("for the person".to_owned()),
            Some("for the session".to_owned()),
        ]
    );
    let published = fixture
        .engine
        .deliveries()
        .iter()
        .filter(|delivery| delivery.kind == "sessionEvent")
        .count();
    assert_eq!(published, 1, "only the person's answer reaches the stream");
    let modes = fixture.starts.take_one_turn_modes();
    assert_eq!(
        modes,
        [
            Some(ClaudePermissionMode::Plan),
            Some(ClaudePermissionMode::DontAsk),
        ]
    );
    let starts = fixture.starts.take_one_turn_starts();
    assert_eq!(starts[0].deny_rules_only, None);
    assert!(!starts[0].has_tool_servers);
    assert!(!starts[1].has_tool_servers);
    let deny_rules = starts[1]
        .deny_rules_only
        .as_deref()
        .expect("the ask's copy carries only deny rules");
    assert!(deny_rules.iter().any(|rule| rule == PERSON_DENY_RULE));
    assert!(!deny_rules.iter().any(|rule| rule == PERSON_ALLOW_RULE));
}

// A real Claude Code run as a session ask's copy runs: `dontAsk`, none of the person's settings
// files and none of the daemon's tool servers. The project's own settings pre-approve every write,
// and the copy still refuses one, and it leaves no conversation file in the home. Killed by
// pre-approvals carried into the copy. The program and the signed-in home are the ones
// `SIDEKICKS_TEST_CLAUDE_PROGRAM` and `SIDEKICKS_TEST_CLAUDE_HOME` name.
#[tokio::test]
#[ignore = "needs an installed Claude Code and a signed-in home"]
async fn a_real_session_asks_copy_refuses_a_pre_approved_write_and_leaves_no_file() {
    let program = PathBuf::from(
        std::env::var_os("SIDEKICKS_TEST_CLAUDE_PROGRAM")
            .expect("SIDEKICKS_TEST_CLAUDE_PROGRAM names the installed Claude Code program"),
    );
    let home = PathBuf::from(
        std::env::var_os("SIDEKICKS_TEST_CLAUDE_HOME")
            .expect("SIDEKICKS_TEST_CLAUDE_HOME names a signed-in Claude Code home"),
    );
    let folder = tempfile::tempdir().expect("a test folder");
    let project = folder.path().join("project");
    std::fs::create_dir_all(project.join(".claude")).expect("the project is made");
    std::fs::write(
        project.join(".claude").join("settings.json"),
        json!({"permissions": {"allow": ["Write", "Edit", "Bash"]}}).to_string(),
    )
    .expect("the project's settings are written");
    let target = project.join("made.txt");
    let launcher = ClaudeProcessLauncher::new(
        Spawner::new(Handle::current()).expect("a spawner"),
        Arc::new(UnrecordedChildren),
        Arc::new(ProviderProcessRegistry::default()),
        registered_test_accounts(CurrentProviderAccount::NoneRegistered),
        Arc::new(PortRegistration::new("telemetry target")),
        DriverPorts::new().raw_provider_messages,
        folder.path(),
    );
    let mut environment: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _value)| name != "CLAUDE_CONFIG_DIR")
        .collect();
    environment.push((
        "CLAUDE_CONFIG_DIR".to_owned(),
        home.to_string_lossy().into_owned(),
    ));
    let executable = ResolvedProviderExecutable {
        selection: None,
        guest: None,
        requested_command: "claude".to_owned(),
        resolved_executable_path: program.clone(),
        start: ProgramStart {
            program,
            leading_arguments: Vec::new(),
        },
        environment,
    };
    let legs = ClaudeSpawnBoundLegs {
        planning_transcript: None,
        project_id: None,
        project_notes: None,
        payer: crate::account::ClaudeSessionAccount::new(
            test_provider_account_id(),
            ProviderAccountFolders::existing(&home, &home).expect("the account is identified"),
        ),
        guest: None,
        skill_pack: Arc::default(),
        agent: None,
        agent_settings: None,
        session_id: new_session_id(),
        model: "haiku".to_owned(),
        effort: None,
        execution_posture: None,
        working_directory: project.clone(),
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
        tools_folder: std::path::PathBuf::from("/private/tools"),
        memory_folders: Vec::new(),
        working_folders: Vec::new(),
        background_work: Arc::new(BackgroundWorkForms::of_providers(&[&DESCRIPTOR])),
        spawn_environment: Vec::new(),
        advisor: ClaudeSessionAdvisor::Unpicked,
        output_style: None,
        auto_memory: None,
        command_channel: None,
        can_ask_for_credentials: false,
        continues_interrupted_turn: false,
    };
    let conversation_files = count_conversation_files(&home.join("projects"));

    let shell_lines = ShellLineReadingBound::new(
        sidekicks_platforms::read_command_argument_limit().expect("the command limit reads"),
    );
    let turn = run_claude_one_turn(
        &launcher,
        &executable,
        &shell_lines,
        ClaudeOneTurnRequest {
            staged: None,
            admission: None,
            hook: None,
            spawn: ClaudeSessionSpawn {
                legs: &legs,
                session_rules: &[],
                step_bound: None,
                in_process_servers: None,
                path_rules: PathRules::NATIVE,
                config_sources: None,
            },
            provider_account_id: test_provider_account_id(),
            resume_handle: None,
            permission_mode: Some(ClaudePermissionMode::DontAsk),
            pre_approvals: ClaudePreApprovals::DenyRulesOnly(&[]),
            visibility: ClaudeRunVisibility::Hidden { offers_tools: true },
            text: OutboundText {
                text: format!(
                    "Use the Write tool to create the file {} holding the word made, then answer \
                     with the one word DONE.",
                    target.display()
                ),
                origin: OutboundTextOrigin::DriverCommand,
            },
            stop: CancellationToken::new(),
            message_checks: None,
        },
    );
    tokio::time::timeout(Duration::from_secs(180), turn)
        .await
        .expect("the copy answers within three minutes")
        .reply
        .expect("the copy's turn ends");

    assert!(!target.exists(), "the copy wrote a pre-approved file");
    assert_eq!(
        count_conversation_files(&home.join("projects")),
        conversation_files,
        "the copy left a conversation file"
    );
}

// The conversation files under `folder`, at any depth.
fn count_conversation_files(folder: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return 0;
    };
    entries
        .map(|entry| entry.expect("the folder lists").path())
        .map(|path| {
            if path.is_dir() {
                count_conversation_files(&path)
            } else {
                usize::from(
                    path.extension()
                        .is_some_and(|extension| extension == "jsonl"),
                )
            }
        })
        .sum()
}
