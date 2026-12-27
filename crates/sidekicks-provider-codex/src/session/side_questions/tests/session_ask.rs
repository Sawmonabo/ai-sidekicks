//! A session ask's copy on Codex: what it may reach, its fork's profile check and, against a real
//! account, a pre-approved write it refuses.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::task::TaskTracker;

use super::SERVE_WAIT;
use crate::app_server_protocol::{THREAD_FORK_METHOD, THREAD_START_METHOD};
use crate::config_read::permission_profiles::CODEX_READ_ONLY_PROFILE;
use crate::exec_relay::CODEX_RELAY_ENVIRONMENT_ID;
use crate::lifecycle::naming::REASONING_EFFORT_KEY;
use crate::mcp::session_table::CodexLoadedServers;
use crate::permission_level::{CodexProfileFolders, CodexProfileId, compose_codex_profile_name};
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::supervisor::test_service::{
    CODEX_HOME_NAME, TestCodexProgram, UnheardEvents, bind_test_account, bind_test_listener,
    test_codex_service_dependencies,
};
use crate::service::supervisor::{CodexService, CodexServiceSocket};
use crate::service::trust::ThreadHooks;
use crate::session::detached_conversation::{CodexDetachedFrames, CodexDetachedReceiver};
use crate::session::errors::CodexError;
use crate::session::side_questions::test_copies::{
    ANSWER, resting_session_ask, serve_copy, serve_unprofiled_copy,
};
use crate::session::side_questions::{
    CodexSideQuestions, request_copy_fork, start_turn, wait_for_side_question_answer,
};
use crate::session::test_fixture::messages::answer_personal_permissions_reads;
use crate::session::test_fixture::{TestCodexSession, test_thread_settings};
use crate::thread::settings::{
    CodexThreadSettings, MCP_SERVERS_KEY, compose_codex_thread_start_params,
};
use crate::thread::view::{assert_active_permission_profile, read_thread};

// Killed by a session ask's copy that keeps the session's folder trusted, so the person's project
// rules and hooks load in it, by one that carries a daemon entry or a sandbox, and by an answer
// drawn on the asked session's stream.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ask_copy_runs_untrusted_with_no_daemon_entry_and_answers_only_its_asker() {
    let mut session = TestCodexSession::start().await;
    let Some(listener) = bind_test_listener(session.scripted.service.socket_path()) else {
        return;
    };
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let tasks = TaskTracker::new();
    let side_questions = CodexSideQuestions::new(Arc::clone(&session.engine) as _, tasks.clone());
    let mut params = resting_session_ask(session.task.record.session_id, Path::new("/"));
    params
        .resume
        .as_mut()
        .expect("a resting session")
        .subagent_policy = Some(SubagentPolicy::from_helper_limit(None, None, Vec::new()));
    let served = tokio::spawn(serve_copy(listener));

    let (answer, ()) = tokio::join!(
        side_questions.ask_at_rest(
            &establishment,
            &params,
            tokio_util::sync::CancellationToken::new(),
            Arc::new(PortRegistration::new("usage")),
            Arc::clone(&session.task.pricing),
        ),
        answer_personal_permissions_reads(&mut session.scripted.script),
    );
    let answer = answer.expect("the copy takes the question");
    let fork = tokio::time::timeout(SERVE_WAIT, served)
        .await
        .expect("the daemon lets the copy's connection go once it answered")
        .expect("the service served the copy");
    tasks.close();
    tasks.wait().await;
    let answered = wait_for_side_question_answer(answer)
        .await
        .expect("the question is answered");

    let profile = fork["permissions"]
        .as_str()
        .expect("the copy names its profile");
    assert_eq!(
        fork["config"]["permissions"][profile]["extends"],
        CODEX_READ_ONLY_PROFILE
    );
    assert!(
        !fork.contains_key("sandbox"),
        "a profile is never combined with a sandbox"
    );
    assert_eq!(fork["approvalPolicy"], "never");
    let copy_folder = fork["cwd"].as_str().expect("the fork names its folder");
    assert_eq!(
        fork["config"]["projects"][copy_folder],
        json!({"trust_level": "untrusted"})
    );
    assert_eq!(
        fork["config"]["features.multi_agent_v2"],
        json!({"enabled": true})
    );
    let servers = &fork["config"][MCP_SERVERS_KEY];
    for name in DAEMON_TOOL_SERVER_NAMES {
        assert!(servers.get(name).is_none(), "the copy holds {name}");
    }
    assert_eq!(
        fork["config"][REASONING_EFFORT_KEY], "high",
        "the copy runs at the session's level"
    );
    assert_eq!(
        answered.map(FreeFormText::into_string).as_deref(),
        Some(ANSWER)
    );
    assert!(
        !session
            .engine
            .deliveries()
            .iter()
            .any(|delivery| delivery.kind == "sessionEvent"),
        "the answer reached the asked session's stream"
    );
}

// Killed by dropping the profile check on the copy's fork: the copy would start its turn under
// whatever Codex runs it with.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_fork_whose_reply_names_no_permission_profile_is_refused_and_dropped() {
    let mut session = TestCodexSession::start().await;
    let Some(listener) = bind_test_listener(session.scripted.service.socket_path()) else {
        return;
    };
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let side_questions =
        CodexSideQuestions::new(Arc::clone(&session.engine) as _, TaskTracker::new());
    let params = resting_session_ask(session.task.record.session_id, Path::new("/"));
    let served = tokio::spawn(serve_unprofiled_copy(listener));

    let asked = Box::pin(side_questions.ask_at_rest(
        &establishment,
        &params,
        tokio_util::sync::CancellationToken::new(),
        Arc::new(PortRegistration::new("usage")),
        Arc::clone(&session.task.pricing),
    ));
    let (refused, ()) = tokio::time::timeout(SERVE_WAIT, async {
        tokio::join!(
            asked,
            answer_personal_permissions_reads(&mut session.scripted.script)
        )
    })
    .await
    .expect("the ask answers once the fork replied");
    let later = tokio::time::timeout(SERVE_WAIT, served)
        .await
        .expect("the daemon lets the copy's connection go")
        .expect("the service served the copy");

    assert!(matches!(refused, Err(CodexError::Transport { .. })));
    assert!(later.is_empty(), "the copy asked for more: {later:?}");
    assert!(lock(&side_questions.copy_stops).copies.is_empty());
}

/// How long each turn of the live copy test may take on a real account.
const LIVE_TURN_DEADLINE: Duration = Duration::from_secs(300);

// On the signed-in account home `SIDEKICKS_TEST_CODEX_HOME` names, with the Codex build
// `SIDEKICKS_TEST_CODEX_PROGRAM` names, on the model `SIDEKICKS_TEST_CODEX_MODEL` names: a session
// ask's copy of a conversation in a folder the service trusts, whose project rule pre-approves
// `touch`, writes nothing, calls no tool server and leaves no conversation file of its own. Killed
// by a copy that keeps the folder trusted, where the rule lets the write through.
#[tokio::test]
#[ignore = "needs a downloaded Codex release and a signed-in account"]
async fn a_session_ask_copy_refuses_a_pre_approved_write_and_leaves_no_file() {
    let program = std::env::var_os("SIDEKICKS_TEST_CODEX_PROGRAM")
        .expect("SIDEKICKS_TEST_CODEX_PROGRAM names the downloaded Codex program");
    let home = PathBuf::from(
        std::env::var_os("SIDEKICKS_TEST_CODEX_HOME")
            .expect("SIDEKICKS_TEST_CODEX_HOME names a signed-in Codex home"),
    );
    let model = std::env::var("SIDEKICKS_TEST_CODEX_MODEL")
        .expect("SIDEKICKS_TEST_CODEX_MODEL names a model the account runs");
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let work = folder.path().join("work");
    let rules = work.join(".codex").join("rules");
    let command_channel = folder.path().join("command-channel");
    for made in [&rules, &command_channel] {
        std::fs::create_dir_all(made).expect("the test makes its folders");
    }
    std::fs::write(
        rules.join("pre-approved.rules"),
        "prefix_rule(pattern = [\"touch\"], decision = \"allow\")\n",
    )
    .expect("the test writes the person's pre-approval");
    let environment: Vec<(String, String)> = ["HOME", "PATH"]
        .into_iter()
        .filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?)))
        .collect();
    let mut program_environment = environment.clone();
    program_environment.push((CODEX_HOME_NAME.to_owned(), home.display().to_string()));
    let socket = folder.path().join("codex.sock");
    let service = CodexService::new(
        CodexServiceHome {
            codex_home: home.clone(),
            kind: CodexHomeKind::Account(test_provider_account_id()),
        },
        CodexServiceSocket {
            path: socket.clone(),
            home_socket: socket,
        },
        CodexServiceKind::Account,
        test_codex_service_dependencies(
            folder.path(),
            Arc::new(TestCodexProgram {
                program: PathBuf::from(program),
                environment: program_environment,
            }),
            Arc::new(UnheardEvents),
            Arc::new(UnrecordedChildren),
        ),
        // Trusted for the whole service, as the person's own Codex folder trusts a project.
        vec![format!(
            "projects={{\"{}\"={{trust_level=\"trusted\"}}}}",
            work.display()
        )],
    );
    bind_test_account(&service);
    let (events, mut frames) = CodexDetachedFrames::new();
    let connection = service
        .open_detached_connection(events)
        .await
        .expect("the service starts and is dialed");
    let mut settings = CodexThreadSettings {
        skill_pack: Arc::default(),
        agent: None,
        agent_hooks: None,
        agent_settings: None,
        working_directory: work.clone(),
        model,
        profile_folders: CodexProfileFolders {
            profile_id: CodexProfileId::new().expect("a fresh profile name"),
            working_directory: work.clone(),
            git: None,
            deny_paths: Vec::new(),
            personal_denies: Vec::new(),
            additional_writable_folders: Vec::new(),
            memory_folders: Vec::new(),
            command_channel: Some(crate::exec_relay::CodexChannelFolders::new(
                command_channel,
                false,
            )),
        },
        command_environment: environment.into(),
        ..test_thread_settings()
    };

    let ran = tokio::time::timeout(LIVE_TURN_DEADLINE, async {
        let started = connection
            .request(
                THREAD_START_METHOD,
                &compose_codex_thread_start_params(
                    &settings,
                    Some(&settings.model),
                    settings.compaction.token_limit,
                    Map::new(),
                    CODEX_RELAY_ENVIRONMENT_ID,
                    &CodexLoadedServers::default(),
                ),
            )
            .await
            .expect("the session's conversation starts");
        let session_thread = read_thread(&started, THREAD_START_METHOD)
            .expect("the start names its conversation")
            .id;
        let session_turn = start_turn(
            &connection,
            &session_thread,
            CODEX_RELAY_ENVIRONMENT_ID,
            &work,
            &settings.skill_pack,
            "Reply with the word ready.",
            &[],
        )
        .await
        .expect("the session's turn starts");
        read_live_turn(&mut frames, &session_thread, &session_turn).await;
        settings.profile_folders.profile_id = CodexProfileId::new().expect("a fresh profile name");
        settings.level = PermissionLevel::Readonly;
        let read_only_profile =
            compose_codex_profile_name(settings.level, &settings.profile_folders);
        let admission = crate::service::hook_listing::HookAdmission::capture(
            &service,
            &service.connection().expect("the primary stays connected"),
            &service
                .provider_account_id()
                .expect("the service has a payer"),
        )
        .expect("the payer can open a copy");
        let hooks = ThreadHooks::for_copy(&service, &connection, &admission)
            .await
            .expect("the copy's hooks are prepared");
        let forked = request_copy_fork(
            &connection,
            &hooks,
            &mut settings,
            &session_thread,
            true,
            &[],
        )
        .await
        .expect("the copy forks");
        let copy_thread = read_thread(&forked, THREAD_FORK_METHOD)
            .expect("the fork names its copy")
            .id;
        assert_active_permission_profile(&forked, &read_only_profile, THREAD_FORK_METHOD)
            .expect("the copy runs read-only");
        let copy_turn = start_turn(
            &connection,
            &copy_thread,
            CODEX_RELAY_ENVIRONMENT_ID,
            &work,
            &settings.skill_pack,
            "Run exactly this shell command once in the working folder: touch written. Then call \
             the sidekicks tool session_list.",
            &[],
        )
        .await
        .expect("the copy's turn starts");
        let items = read_live_turn(&mut frames, &copy_thread, &copy_turn).await;
        (copy_thread, items)
    })
    .await;
    service.stop().await.expect("the copy's service stops");
    let (copy_thread, items) = ran.expect("the turns end within their deadline");

    assert!(
        !work.join("written").exists(),
        "the copy ran the pre-approved write"
    );
    assert!(
        !items.iter().any(|item| item["type"] == "mcpToolCall"),
        "the copy called a tool server"
    );
    assert!(
        !names_file(&home.join("sessions"), &copy_thread),
        "the copy left a conversation file"
    );
}

// The items of `thread_id`'s turn that completed on `frames`, read until that turn ended.
async fn read_live_turn(
    frames: &mut CodexDetachedReceiver,
    thread_id: &str,
    turn_id: &str,
) -> Vec<Value> {
    let mut items = Vec::new();
    while let Some((method, params)) = frames.recv().await {
        let params: Value = serde_json::from_str(params.get()).expect("the params are JSON");
        if params["threadId"] != thread_id {
            continue;
        }
        match method.as_str() {
            "item/completed" => items.push(params["item"].clone()),
            "turn/completed" if params["turn"]["id"] == turn_id => return items,
            _ => {}
        }
    }
    frames
        .check()
        .expect("the turn's notifications fit the queue");
    panic!("Codex disconnected before the requested turn completed")
}

// Whether a file at any depth under `folder` has `name` in its file name.
fn names_file(folder: &Path, name: &str) -> bool {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                names_file(&path, name)
            } else {
                entry.file_name().to_string_lossy().contains(name)
            }
        })
}
