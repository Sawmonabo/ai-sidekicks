//! A session resumed through the driver: a resume Codex refused while it closed the loaded
//! conversation, sent again with the session's settings once the close lands.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ResumeSessionParams};
use sidekicks_provider::driver::test_registry::{new_agent_id, new_session_id};
use sidekicks_provider::port::run_host::test_host::RecordingRunEngine;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, compose_test_resume_params, open_store, spawn_config_on, spawned_build,
    test_provider_account_id,
};
use sidekicks_store::database::writer::test_file::TestDatabase;
use tempfile::TempDir;

use super::super::CodexDriver;
use crate::DESCRIPTOR;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::session::test_fixture::messages::{fork_reply, no_turns};
use crate::session::test_fixture::one_folder::OneFolder;
use crate::session::test_fixture::{
    TEST_THREAD, TestDaemonTurnBindings, codex_test_driver_services,
};
use crate::transport::connection::scripted_service::ScriptedService;

/// A driver on a scripted service, with the stores and ports a resume reaches, and a binding of
/// [`TEST_THREAD`] to resume.
struct ResumeHarness {
    scripted: ScriptedCodexService,
    _database: TestDatabase,
    driver: CodexDriver,
    session_id: SessionId,
    binding: RuntimeBinding,
    _folder: TempDir,
}

// A resume Codex refuses while it closes the loaded conversation waits for the close and loads the
// conversation again with the session's settings. Killed by no retry: the refusal fails the resume.
#[tokio::test]
async fn a_resume_refused_while_closing_is_sent_again() {
    let mut harness = ResumeHarness::start().await;
    let mut resumes = Vec::new();
    let mut loaded_reads = 0;

    let resumed = harness
        .resume(|script, sent| match sent["method"].as_str() {
            Some("thread/loaded/list") => {
                loaded_reads += 1;
                // Loaded at the resume's first read, closed by the read that confirms the close.
                let loaded = if loaded_reads == 1 {
                    json!([TEST_THREAD])
                } else {
                    json!([])
                };
                script.answer(sent, &json!({"data": loaded, "nextCursor": null}));
            }
            Some("thread/resume") => {
                resumes.push(sent.clone());
                if resumes.len() == 1 {
                    script.send(&json!({
                        "jsonrpc": "2.0",
                        "id": sent["id"],
                        "error": {
                            "code": -32600,
                            "message": format!(
                                "thread {TEST_THREAD} is closing; retry thread/resume after the \
                                 thread is closed"
                            ),
                        },
                    }));
                } else {
                    script.answer(sent, &resumed_thread(sent, &json!({"type": "idle"})));
                }
            }
            _ => answer_resume_request(script, sent),
        })
        .await;

    assert!(
        matches!(resumed, DriverResumeResult::Resumed { .. }),
        "the conversation resumes: {resumed:?}"
    );
    let [joined, loaded] = resumes.as_slice() else {
        panic!("the resume is sent twice: {resumes:?}");
    };
    // Either attempt can load from disk. Only a known cold resume with no
    // requested effort omits the model so Codex can restore its persisted effort.
    for request in [joined, loaded] {
        assert_eq!(request["params"]["threadId"], TEST_THREAD);
        assert!(request["params"]["config"].is_object());
        assert!(request["params"]["permissions"].is_string());
    }
    assert_eq!(joined["params"]["model"], "gpt-5");
    assert!(loaded["params"]["model"].is_null());
}

impl ResumeHarness {
    // A harness whose binding keeps no recovery data.
    async fn start() -> Self {
        let folder = tempfile::tempdir().expect("a test folder");
        let scripted = start_scripted_codex_service();
        scripted.report_version("codex-cli 0.163.0");
        let database = TestDatabase::new(schema_parts());
        let bindings = Arc::new(open_store(&database).await);
        let engine = Arc::new(RecordingRunEngine::default());
        let mut services = codex_test_driver_services();
        services.runtime_bindings = Arc::clone(&bindings) as _;
        let ports = &services.ports;
        assert!(ports.run_engine.register(Arc::clone(&engine) as _).is_ok());
        assert!(
            ports
                .inbound_dispatch
                .register(Arc::clone(&engine) as _)
                .is_ok()
        );
        let agent_id = new_agent_id();
        assert!(
            ports
                .daemon_turn_bindings
                .register(Arc::new(TestDaemonTurnBindings::new(
                    agent_id,
                    Arc::clone(&services.execution_postures)
                )))
                .is_ok()
        );
        assert!(
            ports
                .spawn_contexts
                .register(Arc::new(OneFolder(folder.path().join("work"))) as _)
                .is_ok()
        );
        let mut driver = CodexDriver::new(&services);
        driver.registry = CodexServiceRegistry::holding(&scripted);
        let mut input = binding_input(
            spawn_config_on(test_provider_account_id()),
            spawned_build("0.130.0", "/opt/codex/bin"),
        );
        input.provider_name = DESCRIPTOR.provider_id();
        input.resume_handle = Some(TEST_THREAD.to_owned());
        let binding = bindings
            .create(input)
            .await
            .expect("the binding is recorded");
        Self {
            scripted,
            _database: database,
            driver,
            session_id: new_session_id(),
            binding,
            _folder: folder,
        }
    }

    // Resumes the harness's binding naming no live run, `answer` answering as the service each
    // request the resume sends.
    async fn resume(&mut self, answer: impl FnMut(&ScriptedService, &Value)) -> DriverResumeResult {
        self.scripted.add_session_environments(self.session_id);
        let params = compose_test_resume_params(self.session_id, &self.binding, Vec::new());
        Box::pin(drive_resume(
            &self.driver,
            &mut self.scripted.script,
            params,
            answer,
        ))
        .await
    }
}

// Drives `params`' resume through `driver`, `answer` answering as the service each request it
// sends, and answers its result.
async fn drive_resume(
    driver: &CodexDriver,
    script: &mut ScriptedService,
    params: ResumeSessionParams,
    mut answer: impl FnMut(&ScriptedService, &Value),
) -> DriverResumeResult {
    let resuming = driver.resume_session(params);
    tokio::pin!(resuming);
    let mut selected = Value::Null;
    loop {
        tokio::select! {
            resumed = &mut resuming => return resumed.expect("the resume answers"),
            sent = script.next_sent() => match sent["method"].as_str() {
                Some("thread/settings/update") if sent["params"]["environments"].is_array() => {
                    selected = sent.clone();
                    script.answer(&sent,&json!({}));
                }
                Some("thread/read") => script.answer(&sent, &fork_reply(TEST_THREAD,&selected)),
                _ => answer(script, &sent),
            },
        }
    }
}

// Answers one request a resume sends, as the service holding no conversation loaded: the resume of
// the conversation in place under the profile it asks for, and every other step as done.
fn answer_resume_request(script: &ScriptedService, sent: &Value) {
    let answer = match sent["method"].as_str() {
        Some("thread/loaded/list") => json!({"data": [], "nextCursor": null}),
        Some("plugin/installed") => json!({"marketplaces": []}),
        Some("config/read") => json!({"config": {}, "origins": {}, "layers": []}),
        Some("thread/resume") => resumed_thread(sent, &json!({"type": "idle"})),
        Some("thread/turns/list") => no_turns(),
        Some("thread/goal/get") => json!({"goal":null}),
        Some("configRequirements/read") => json!({"requirements":null}),
        Some("thread/backgroundTerminals/list") => json!({"data": []}),
        Some("thread/backgroundTerminals/clean" | "thread/settings/update") => json!({}),
        Some("thread/unsubscribe") => json!({"status": "unsubscribed"}),
        Some("account/rateLimits/read") => json!({"rateLimits": null}),
        other => panic!("the resume sent {other:?}"),
    };
    script.answer(sent, &answer);
}

// The reply to the `thread/resume` `sent`: its conversation, standing at `status`, under the
// profile it asks for, on the model every resume reply names.
fn resumed_thread(sent: &Value, status: &Value) -> Value {
    json!({
        "thread": {
            "id": sent["params"]["threadId"],
            "sessionId": "codex-session",
            "status": status,
        },
        "model": "gpt-5.4",
        "activePermissionProfile": {"id": sent["params"]["permissions"]},
    })
}
