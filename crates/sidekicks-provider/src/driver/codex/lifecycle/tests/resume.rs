//! A session resumed through the driver: its conversation's fixed start carried from binding to
//! binding, a loaded conversation joined as it runs, and a resume Codex refused while closing the
//! conversation sent again.

use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::SessionContextReading;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::TestDatabase;
use tempfile::TempDir;

use super::super::CodexDriver;
use crate::driver::codex::service::registry::CodexServiceRegistry;
use crate::driver::codex::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_codex_service,
};
use crate::driver::codex::session::test_fixture::one_folder::OneFolder;
use crate::driver::codex::session::test_fixture::{TEST_THREAD, TestDaemonTurnBindings, no_turns};
use crate::driver::codex::transport::connection::scripted_service::ScriptedService;
use crate::driver::schema::schema_parts;
use crate::driver::session_control::{DriverResumeResult, LiveRunResume, ResumeSessionParams};
use crate::driver::test_registry::{new_agent_id, new_session_id, test_driver_services};
use crate::port::context_reading_publisher::ContextReadingPublisher;
use crate::port::permission_ask::test_port::RecordedAsks;
use crate::port::run_host::test_host::RecordingRunEngine;
use crate::runtime_binding::store::{RuntimeBinding, RuntimeBindingStore};
use crate::runtime_binding::test_store::{
    binding_input, compose_test_resume_params, open_store, spawn_config_on, spawned_build,
    test_provider_account_id,
};

/// Every context reading the driver publishes, in order.
#[derive(Default)]
struct CollectedReadings(Mutex<Vec<SessionContextReading>>);

impl ContextReadingPublisher for CollectedReadings {
    fn publish_context_reading(&self, reading: SessionContextReading) {
        lock(&self.0).push(reading);
    }
}

/// A driver on a scripted service, with the stores and ports a resume reaches, and a binding of
/// [`TEST_THREAD`] to resume.
struct ResumeHarness {
    scripted: ScriptedCodexService,
    database: TestDatabase,
    bindings: Arc<RuntimeBindingStore>,
    engine: Arc<RecordingRunEngine>,
    readings: Arc<CollectedReadings>,
    asks: Arc<RecordedAsks>,
    driver: CodexDriver,
    session_id: SessionId,
    binding: RuntimeBinding,
    _folder: TempDir,
}

impl ResumeHarness {
    // A harness whose binding keeps `runtime_metadata`.
    async fn start(runtime_metadata: Map<String, Value>) -> Self {
        let folder = tempfile::tempdir().expect("a test folder");
        let scripted = start_scripted_codex_service();
        scripted.report_version("codex-cli 0.163.0");
        let database = TestDatabase::new(schema_parts());
        let bindings = Arc::new(open_store(&database).await);
        let engine = Arc::new(RecordingRunEngine::default());
        let readings = Arc::new(CollectedReadings::default());
        let asks = Arc::new(RecordedAsks::default());
        let mut services = test_driver_services();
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
                .register(Arc::new(TestDaemonTurnBindings::new(agent_id)))
                .is_ok()
        );
        assert!(
            ports
                .spawn_contexts
                .register(Arc::new(OneFolder(folder.path().join("work"))) as _)
                .is_ok()
        );
        assert!(
            ports
                .context_readings
                .register(Arc::clone(&readings) as _)
                .is_ok()
        );
        assert!(
            ports
                .permission_asks
                .register(Arc::clone(&asks) as _)
                .is_ok()
        );
        let mut driver = CodexDriver::new(&services);
        driver.registry = CodexServiceRegistry::holding(&scripted);
        let mut input = binding_input(
            spawn_config_on(test_provider_account_id()),
            spawned_build("0.130.0", "/opt/codex/bin"),
        );
        input.resume_handle = Some(TEST_THREAD.to_owned());
        input.runtime_metadata = runtime_metadata;
        let binding = bindings
            .create(input)
            .await
            .expect("the binding is recorded");
        Self {
            scripted,
            database,
            bindings,
            engine,
            readings,
            asks,
            driver,
            session_id: new_session_id(),
            binding,
            _folder: folder,
        }
    }

    // Resumes the harness's binding naming `live_runs`, `answer` answering as the service each
    // request the resume sends.
    async fn resume(
        &mut self,
        live_runs: Vec<LiveRunResume>,
        answer: impl FnMut(&ScriptedService, &Value),
    ) -> DriverResumeResult {
        let params = compose_test_resume_params(self.session_id, &self.binding, live_runs);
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
    loop {
        tokio::select! {
            resumed = &mut resuming => return resumed.expect("the resume answers"),
            sent = script.next_sent() => answer(script, &sent),
        }
    }
}

// Answers one request a resume sends, as the service holding no conversation loaded: the resume of
// the conversation in place under the profile it asks for, and every other step as done.
fn answer_resume_request(script: &ScriptedService, sent: &Value) {
    let answer = match sent["method"].as_str() {
        Some("thread/loaded/list") => json!({"data": [], "nextCursor": null}),
        Some("config/read") => json!({"config": {}, "origins": {}}),
        Some("thread/resume") => resumed_thread(sent, &json!({"type": "idle"})),
        Some("thread/turns/list") => no_turns(),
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

// The settings a `thread/resume` `sent` carries: each of its params with a value but the
// conversation and the history's paging.
fn sent_settings(sent: &Value) -> Vec<String> {
    sent["params"]
        .as_object()
        .expect("a resume sends params")
        .iter()
        .filter(|(name, value)| {
            !value.is_null()
                && !["threadId", "excludeTurns", "initialTurnsPage"].contains(&name.as_str())
        })
        .map(|(name, _)| name.clone())
        .collect()
}

// A resume Codex refuses while it closes the loaded conversation waits for the close and loads the
// conversation again with the session's settings. Killed by no retry: the refusal fails the resume.
#[tokio::test]
async fn a_resume_refused_while_closing_is_sent_again() {
    let mut harness = ResumeHarness::start(Map::new()).await;
    let mut resumes = Vec::new();
    let mut loaded_reads = 0;

    let resumed = harness
        .resume(Vec::new(), |script, sent| match sent["method"].as_str() {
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
    // The join of the loaded conversation sends no setting; the load after its close sends them.
    assert_eq!(sent_settings(joined), Vec::<String>::new());
    assert!(sent_settings(loaded).contains(&"model".to_owned()));
}
