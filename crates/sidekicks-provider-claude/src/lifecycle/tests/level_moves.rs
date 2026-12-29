//! A session's level and mode moves reached through the driver: the person's own and one that
//! follows a mode Claude Code reported running.

use std::path::Path;
use std::sync::Arc;

use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::agent::definition::{AgentMemoryScope, ToolName};
use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::agent_run::memory::AgentMemory;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::session_control::{PermissionCheck, UpdatePermissionLevelParams};
use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};
use sidekicks_provider::run::posture::{RunDelivery, compose_execution_posture};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_store::data_folder::agent_memory_folder;
use sidekicks_workspace::run_setup_gates::{RunSetupContext, RunSetupGate};

use super::RecordedRule;
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::rules::compose_path_content;
use crate::session::scripted::channel::{ScriptedAnswer, ScriptedChannel};
use crate::session::scripted::driver::{ScriptedDriver, create_params};
use crate::session::scripted::{hand_scripted_frame, scripted_posture, settle};
use crate::session::transport::control::ClaudePermissionMode;
use crate::spawn::legs::assert_claude_session_realization;

// A reported Sandboxed level moved through the driver sends no mode, fails the sandbox closed and
// takes the report as the mode the process runs; where the sandbox cannot start it also tells the
// person, and where it runs it tells no one. Killed by moving a reported level as the person's own
// move, by a `set_permission_mode` sent for a mode Claude Code runs already, by the sandbox
// omitted from the flag settings or sent without failing closed, running its commands unasked or
// closing its escape, by the work folder's edits left unallowed, by the file tools not held to the
// working directories, by granting every agent's memory or leaving this agent's notes
// inaccessible to file tools or open to commands, by a card's file
// allow kept at Sandboxed, by the notice dropped or sent whatever Claude Code reports, by the
// reported mode not taken as the one the process runs, by a run checked against the posture
// the process was spawned at rather than the one it was moved to, and by a person's move whose
// rules Claude Code refuses leaving the process at the move's mode instead of sending it back.
#[rstest]
#[case::the_sandbox_cannot_run(false, 1)]
#[case::the_sandbox_runs(true, 0)]
#[tokio::test(start_paused = true)]
async fn a_reported_sandboxed_level_fails_closed_and_tells_only_where_the_sandbox_cannot_run(
    #[case] sandbox_enabled: bool,
    #[case] notices: usize,
) {
    let fixture = ScriptedDriver::new();
    let channel = Arc::new(ScriptedChannel::default());
    channel.answer(
        "get_memory_dialog",
        ScriptedAnswer::Reply(json!({"auto_memory": {"enabled": true, "toggleable": true}})),
    );
    let session_id = new_session_id();
    let memory_folder = agent_memory_folder(&fixture.services.data_folder).join("analyst");
    let mut params = create_params(session_id);
    params.agent_settings = Some(AgentSettings {
        native_access: None,
        native_role: None,
        hooks: None,
        memory: Some(AgentMemory::new(
            ToolName::new("analyst".to_owned()).expect("a valid agent name"),
            memory_folder.clone(),
            AgentMemoryScope::User,
            false,
        )),
        turn_cap: None,
        tool_allowlist: None,
        instructions: String::new(),
    });
    fixture.starts.script_session(Arc::clone(&channel));
    fixture
        .driver
        .create_session(params)
        .await
        .expect("the session opens");
    ScriptedDriver::wait_for_hooks_listing(&channel).await;
    let parts = fixture.driver.composed_parts().expect("composed");
    let live = parts
        .slots()
        .live_session(session_id)
        .expect("the session is live");
    let run_at = async |posture| {
        let run_id = new_run_id();
        let authority = &fixture.services.execution_postures;
        authority
            .assert_run_ready(&RunSetupContext {
                run_id,
                session_id,
                opening_words: None,
                workspace_id: None,
                parent_run: None,
                execution_posture: posture,
            })
            .await
            .expect("the test run is admitted");
        StartRunParams {
            delivery: Some(RunDelivery::new(Arc::clone(authority))),
            ..super::start_params(&fixture, session_id, run_id)
        }
    };
    let plain_sandbox = compose_execution_posture(PermissionLevel::Sandboxed, None);
    assert!(matches!(
        assert_claude_session_realization(&run_at(plain_sandbox).await, &live),
        Err(ClaudeSessionError::Unavailable {
            reason: ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
            ..
        })
    ));
    assert!(
        fixture
            .services
            .ports
            .session_rules
            .register(Arc::new(RecordedRule(ProviderAskRule {
                command_patterns: Vec::new(),
                kind: RememberedScopeKind::Session,
                sense: RememberedRuleSense::Allow,
                action: ToolCallActionKind::FileChange,
                subject: "/elsewhere/notes.md".to_owned(),
            })))
            .is_ok()
    );
    let start = fixture.next_start().await;
    hand_scripted_frame(
        &start,
        &parts.run_start.routes,
        session_id,
        &json!({
            "type": "system", "subtype": "status", "session_id": start.provider_session_id,
            "permissionMode": "dontAsk",
        }),
    );
    let report = fixture
        .driver
        .reported_level(session_id)
        .expect("the process reported a mode change");
    assert_eq!(report.level, Some(PermissionLevel::Sandboxed));
    let sent_before = channel.control_requests().len();
    // The repository's git folder sits apart from the working folder, as a session's does.
    let repository = fixture.home.join("repository.git");
    std::fs::create_dir_all(&repository).expect("the stand-in git folder is made");
    let canonical = resolve_real_path(&repository)
        .await
        .expect("the git folder resolves");
    let git_folder = FilesystemPath::new(canonical.to_string_lossy().into_owned())
        .expect("the stand-in git folder is a path");

    fixture
        .driver
        .update_permission_level(UpdatePermissionLevelParams {
            session_id,
            execution_posture: compose_execution_posture(
                PermissionLevel::Sandboxed,
                Some(git_folder.clone()),
            ),
            check: Some(PermissionCheck::reported(None, report)),
            is_provider_reported: true,
        })
        .await
        .expect("the reported level is followed");

    let sent = channel.control_requests().split_off(sent_before);
    assert!(
        sent.iter()
            .all(|request| request["subtype"] != "set_permission_mode")
    );
    let flag_settings: Vec<_> = sent
        .iter()
        .filter(|request| request["subtype"] == "apply_flag_settings")
        .collect();
    assert_eq!(flag_settings.len(), 1);
    let sandbox = &flag_settings[0]["settings"]["sandbox"];
    assert_eq!(sandbox["enabled"], true);
    assert_eq!(sandbox["failIfUnavailable"], true);
    assert_eq!(sandbox["autoAllowBashIfSandboxed"], true);
    assert_eq!(sandbox["allowUnsandboxedCommands"], false);
    let permissions = &flag_settings[0]["settings"]["permissions"];
    let allow = permissions["allow"]
        .as_array()
        .expect("the allowed tool rules");
    let denied = sandbox["filesystem"]["denyWrite"]
        .as_array()
        .expect("the command write exclusions");
    let allows = |tool: &str, folder: &Path| {
        let path = compose_path_content(
            &folder.to_string_lossy(),
            live.spawn_bound_legs.path_rules(),
        );
        allow.contains(&json!(format!("{tool}({path}/**)")))
    };
    assert!(allows("Edit", &fixture.work));
    assert_eq!(permissions["blockWritesOutsideWorkingDirectories"], true);
    assert_eq!(permissions["additionalDirectories"], json!([memory_folder]));
    assert!(denied.contains(&json!(memory_folder)));
    for tool in ["Read", "Edit"] {
        assert!(allows(tool, &memory_folder));
    }
    assert!(!live.spawn_bound_legs.memory_folders.is_empty());
    for root in &live.spawn_bound_legs.memory_folders {
        assert!(denied.contains(&json!(root)));
        for tool in ["Read", "Edit"] {
            assert!(!allows(tool, root));
        }
    }
    assert!(allow.iter().all(|rule| {
        !rule
            .as_str()
            .is_some_and(|rule| rule.contains("/elsewhere/"))
    }));
    hand_scripted_frame(
        &start,
        &parts.run_start.routes,
        session_id,
        &json!({
            "type": "system", "subtype": "init", "session_id": start.provider_session_id,
            "sandbox_enabled": sandbox_enabled,
        }),
    );
    settle().await;
    let unavailable: Vec<_> = fixture
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| delivery.kind == "sessionNotice")
        .filter_map(|delivery| delivery.payload)
        .filter(|notice| notice["kind"] == "levelUnavailable")
        .collect();
    assert_eq!(unavailable.len(), notices);
    assert!(
        unavailable
            .iter()
            .all(|notice| notice["level"] == "sandboxed")
    );
    // A run declaring the moved posture runs on the process; one declaring the spawn's does not.
    let moved = compose_execution_posture(PermissionLevel::Sandboxed, Some(git_folder));
    assert!(assert_claude_session_realization(&run_at(moved).await, &live).is_ok());
    assert!(matches!(
        assert_claude_session_realization(&run_at(scripted_posture()).await, &live),
        Err(ClaudeSessionError::Unavailable {
            reason: ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
            ..
        })
    ));
    live.permission_mode
        .note_report("dontAsk", "system", &live.admitted_provider_account_id());
    assert_eq!(live.permission_mode.reported_level(), None);

    let sent_before = channel.control_requests().len();
    channel.answer("apply_flag_settings", ScriptedAnswer::Refused);
    for mode in ["acceptEdits", "dontAsk"] {
        channel.answer(
            "set_permission_mode",
            ScriptedAnswer::Reply(json!({"mode": mode})),
        );
    }
    let moved = fixture
        .driver
        .update_permission_level(UpdatePermissionLevelParams {
            session_id,
            execution_posture: compose_execution_posture(PermissionLevel::Ask, None),
            check: None,
            is_provider_reported: false,
        })
        .await;
    let modes: Vec<_> = channel
        .control_requests()
        .split_off(sent_before)
        .into_iter()
        .filter(|request| request["subtype"] == "set_permission_mode")
        .filter_map(|request| request["mode"].as_str().map(str::to_owned))
        .collect();
    assert!(moved.is_err() && modes == ["acceptEdits", "dontAsk"]);
    assert_eq!(
        live.permission_mode.running(),
        ClaudePermissionMode::DontAsk
    );
}
