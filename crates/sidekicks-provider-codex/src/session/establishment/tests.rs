use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::callback_tools::host::test_host::completing_callback_tool_host;
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_provider::port::tool_server_route::{
    OpenedToolServerRoute, ToolServerConversation, ToolServerOpening, ToolServerOwner,
    ToolServerRoute, ToolServerRouteEntry, ToolServerSpawn,
};
use sidekicks_provider::process_identity::ProviderProcessIds as _;
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;

use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::test_fixture::messages::{
    answer_loaded_servers_reads, answer_personal_permissions_reads, fork_reply, no_turns,
};
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession, create_session_params};

mod adoption;
mod answered;
mod continuation;
mod held;
mod joined_service;
mod runs_left_standing;
mod unanswered_start;

/// A fixed listener, expecting the exact prior address only when the port still matches.
struct EveryEntryRoute {
    expected_adoption: Option<ToolServerConversation>,
}

// A start Codex runs under another profile than the level's, as it does where the person's
// managed requirements disallow that one, keeps its conversation and holds the level the running
// profile gives, read from the person's own profiles at the session's folder, for the daemon to
// store. Killed by dropping the fallback's read, and by reading the level from the asked profile.
#[tokio::test(start_paused = true)]
async fn a_start_codex_runs_under_another_profile_holds_the_level_that_profile_gives() {
    let mut session = TestCodexSession::start().await;
    session.scripted.report_version("codex-cli 0.163.0");
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let session_id = SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
    session.scripted.add_session_environments(session_id);
    let params = create_session_params(session_id);

    let created = tokio::spawn(async move {
        establishment.create(&params).await.map(|(_, established)| {
            established
                .record
                .fallback_level
                .map(|fallback| (fallback.level, fallback.needs_follow))
        })
    });
    let script = &mut session.scripted.script;
    answer_personal_permissions_reads(script).await;
    answer_loaded_servers_reads(script).await;
    let started = script.next_sent().await;
    assert_eq!(started["method"], "thread/start");
    script.answer(
        &started,
        &json!({
            "thread": {"id": "thread-started", "sessionId": "codex-session"},
            "activePermissionProfile": {"id": "managed-default"},
            "approvalPolicy": "never",
        }),
    );
    let read = script.next_sent().await;
    assert_eq!(read["method"], "thread/read");
    script.answer(&read, &fork_reply("thread-started", &started));
    let profiles = script.next_sent().await;
    assert_eq!(profiles["method"], "config/read");
    assert_eq!(profiles["params"]["cwd"], started["params"]["cwd"]);
    script.answer(
        &profiles,
        &json!({
            "config": {"permissions": {"managed-default": {"extends": ":workspace"}}},
            "origins": {},
        }),
    );

    assert_eq!(
        created
            .await
            .expect("the create's task ends")
            .expect("the start keeps its conversation"),
        Some((PermissionLevel::Sandboxed, true))
    );
}

// A start that sends the daemon's hook rows reads them back on the new conversation, and one
// whose `hooks/list` lacks a row fails and lets the conversation go before its first turn.
// Killed by dropping the start's check, and by dropping the let-go after it fails.
#[tokio::test(start_paused = true)]
async fn a_start_whose_hook_rows_codex_does_not_list_lets_its_conversation_go() {
    let mut session = TestCodexSession::start().await;
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let route: Arc<dyn ToolServerRoute> = Arc::new(EveryEntryRoute {
        expected_adoption: None,
    });
    assert!(
        establishment
            .dependencies
            .tool_server_route
            .register(route)
            .is_ok()
    );
    assert!(
        establishment
            .dependencies
            .callback_tool_host
            .register(completing_callback_tool_host())
            .is_ok()
    );
    let session_id = SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
    session.scripted.add_session_environments(session_id);
    let params = create_session_params(session_id);

    let created = tokio::spawn(async move { establishment.create(&params).await.map(|_| ()) });
    let script = &mut session.scripted.script;
    let mut methods = Vec::new();
    let mut started = Value::Null;
    loop {
        let sent = script.next_sent().await;
        let method = sent["method"].as_str().unwrap_or_default().to_owned();
        match method.as_str() {
            "plugin/installed" => script.answer(&sent, &json!({"marketplaces": []})),
            "config/read" => {
                script.answer(&sent, &json!({"config": {}, "origins": {}, "layers": []}));
            }
            "configRequirements/read" => script.answer(&sent, &json!({"requirements": null})),
            "thread/read" => script.answer(&sent, &fork_reply("thread-started", &started)),
            "thread/start" => {
                started = sent.clone();
                script.answer(
                    &sent,
                    &json!({
                        "thread": {"id": "thread-started", "sessionId": "codex-session"},
                        "activePermissionProfile": {
                            "id": sent["params"]["config"]["default_permissions"],
                        },
                    }),
                );
            }
            "hooks/list" => script.answer(&sent, &json!({"data": []})),
            "thread/unsubscribe" => {
                assert_eq!(sent["params"]["threadId"], "thread-started");
                script.answer(&sent, &json!({"status": "unsubscribed"}));
                methods.push(method);
                break;
            }
            other => panic!("the start sends no {other}"),
        }
        methods.push(method);
    }

    assert_eq!(
        methods,
        [
            "config/read",
            "configRequirements/read",
            "config/read",
            "configRequirements/read",
            "config/read",
            "plugin/installed",
            "config/read",
            "thread/start",
            "thread/read",
            "hooks/list",
            "thread/unsubscribe"
        ]
    );
    assert!(created.await.expect("the create's task ends").is_err());
    assert_eq!(
        session.scripted.service.threads_of(&session_id),
        Vec::<String>::new()
    );
}

// Killed by dropping the release of the registration the resume made, and by moving the record
// onto the new service before the mode's update answers.
#[tokio::test(start_paused = true)]
async fn a_resume_whose_mode_update_fails_leaves_the_record_and_the_new_service_as_they_were() {
    let mut session = TestCodexSession::start().await;
    let session_id = session.task.record.session_id;

    let (second, result, _) = resume_on_second_service(
        &mut session,
        4242,
        json!({"error": {"code": -32600, "message": "the mode is refused"}}),
        ResumeFunctionLegs::default(),
        json!({}),
    )
    .await;

    assert!(matches!(result, DriverResumeResult::Failed { .. }));
    let record = &session.task.record;
    assert!(Arc::ptr_eq(&record.service, &session.scripted.service));
    assert_eq!(record.binding_id, None);
    assert_eq!(second.service.threads_of(&session_id), Vec::<String>::new());
    assert_eq!(
        session.scripted.service.threads_of(&session_id),
        [TEST_THREAD.to_owned()]
    );
    assert_eq!(session.processes.process_identity(&session_id), None);
}

impl ToolServerRoute for EveryEntryRoute {
    fn open(
        &self,
        spawn: ToolServerSpawn,
        _owner: ToolServerOwner,
        server_names: &[&'static str],
        opening: ToolServerOpening<'_>,
    ) -> Option<OpenedToolServerRoute> {
        let prior = match opening {
            ToolServerOpening::Adopt(previous) => Some(previous),
            ToolServerOpening::New | ToolServerOpening::Rejoin(_) => None,
        };
        assert_eq!(prior, self.expected_adoption);
        let entries = server_names
            .iter()
            .map(|server_name| ToolServerRouteEntry {
                server_name: (*server_name).to_owned(),
                url: format!("http://127.0.0.1:1/tools/{server_name}"),
                http_headers: vec![("Authorization".to_owned(), "Bearer spawn-secret".to_owned())],
                tool_input_schema_max_bytes: 4_096,
            })
            .collect();
        let mut opened = OpenedToolServerRoute::new(spawn.conversation, entries, Box::new(()));
        opened.adopted = prior;
        Some(opened)
    }

    fn listen_port(&self) -> u16 {
        1
    }
}

// Resumes the test session's conversation in place on a second service whose process is
// `process_id` and which the session is attached to, reporting on `function_legs`, its script
// answering the config read with `loaded_servers`, the resume and its history, the mode's update
// with `mode_answer` (an error where it holds one) and the auth read a failure is classified by;
// answers the server table the resume sent, checking the read came before it.
async fn resume_on_second_service(
    session: &mut TestCodexSession,
    process_id: u32,
    mode_answer: Value,
    function_legs: ResumeFunctionLegs,
    loaded_servers: Value,
) -> (ScriptedCodexService, DriverResumeResult, Value) {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let mut second = start_scripted_codex_service();
    second.report_version("codex-cli 0.163.0");
    second.report_process(process_id);
    second.add_session_environments(session.task.record.session_id);
    // Attached first, as a move to a new service attaches the session before it resumes there.
    second
        .service
        .attach_session(session.task.record.inbound.clone());
    let script = &mut second.script;
    let mut resume_table = None;
    let service_side = async {
        let mut has_read = false;
        let mut selected = Value::Null;
        loop {
            let sent = script.next_sent().await;
            match sent["method"].as_str() {
                Some("plugin/installed") => script.answer(&sent, &json!({"marketplaces": []})),
                Some("config/read") => {
                    has_read = true;
                    script.answer(
                        &sent,
                        &json!({
                            "config": {"mcp_servers": loaded_servers},
                            "origins": {},
                            "layers": [],
                        }),
                    );
                }
                Some("thread/goal/get") => script.answer(&sent, &json!({"goal": null})),
                Some("thread/settings/update") if sent["params"]["environments"].is_array() => {
                    selected = sent.clone();
                    script.answer(&sent, &json!({}));
                }
                Some("thread/read") => script.answer(&sent, &fork_reply(TEST_THREAD, &selected)),
                Some("thread/resume") => {
                    assert!(has_read, "the resume is sent after its own read");
                    resume_table = Some(sent["params"]["config"]["mcp_servers"].clone());
                    script.answer(&sent, &fork_reply(TEST_THREAD, &sent));
                }
                Some("thread/turns/list") => script.answer(&sent, &no_turns()),
                Some("thread/settings/update") if mode_answer.get("error").is_some() => {
                    let mut refusal = mode_answer.clone();
                    refusal["jsonrpc"] = json!("2.0");
                    refusal["id"] = sent["id"].clone();
                    script.send(&refusal);
                }
                Some("thread/settings/update") => script.answer(&sent, &mode_answer),
                Some("thread/unsubscribe") => {
                    assert_eq!(sent["params"]["threadId"], TEST_THREAD);
                    script.answer(&sent, &json!({"status": "unsubscribed"}));
                }
                Some("account/read") => script.answer(&sent, &json!({"account": null})),
                method => panic!("the service was not asked {method:?}"),
            }
        }
    };
    let (mut task, _) = session.task.split();
    let resume = Box::pin(establishment.resume_in_place(
        &mut task,
        Arc::clone(&second.service),
        mint_runtime_binding_id(),
        function_legs,
        false,
        crate::session::recovery::ResumeSource::Recovered,
    ));
    // The registry holds the first service, so the reads of the person's denies reach its script.
    let first_script = &mut session.scripted.script;
    let resume = async {
        let (resumed, ()) = tokio::join!(resume, answer_personal_permissions_reads(first_script));
        resumed
    };
    let resumed = tokio::select! {
        resumed = resume => resumed,
        () = service_side => unreachable!("the service answers until the resume ends"),
    };
    (
        second,
        resumed.outcome.result,
        resume_table.unwrap_or_default(),
    )
}
