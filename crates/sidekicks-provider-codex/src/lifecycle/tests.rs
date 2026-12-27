//! A Codex session live in the composed driver: its record on a scripted service, its task the
//! driver's own, one run on a live turn, and the run engine's and the run queue's intake recorded;
//! and a driver on a Codex folder of a test's own, with a service of the test's listening there.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use interprocess::local_socket::traits::tokio::Listener as _;
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::bind_socket_listener;
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::schema::schema_parts;
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_provider::driver::test_registry::{
    RecordedQueue, new_agent_id, new_run_id, new_session_id,
};
use sidekicks_provider::port::question::QuestionPort;
use sidekicks_provider::port::run_host::test_host::RecordingRunEngine;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBindingMove, RuntimeBindingRebind, RuntimeBindingStore,
};
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, open_store, spawn_config_on, spawned_build, test_provider_account_id,
};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::writer::test_file::TestDatabase;

use super::CodexDriver;
use super::intake::CodexSessionIntake;
use crate::DESCRIPTOR;
use crate::notification_routing::CodexRoutedFrames;
use crate::run::routes::CodexRunBinding;
use crate::service::registry::{CodexServiceRegistry, home_socket_path};
use crate::service::supervisor::test_service::{
    ScriptedCodexService, StandInReplies, answer_as_codex_service, start_scripted_codex_service,
    write_failing_codex,
};
use crate::session::context_reading::CodexContextStart;
use crate::session::inbound::codex_session_inbound;
use crate::session::state::{CodexSteerContent, CodexTurnInput, CodexTurnMessage};
use crate::session::test_fixture::messages::turn_completed;
use crate::session::test_fixture::one_folder::OneFolder;
use crate::session::test_fixture::{
    TEST_THREAD, TestDaemonTurnBindings, codex_test_driver_services, open_test_record,
};
use crate::transport::connection::scripted_service::ScriptedService;

mod caller_check;
mod commands;
mod controls;
mod export_usage;
mod intake;
mod kept_turns;
mod off_stream_usage;
mod peer_messages;
mod questions;
mod resume;
mod rule_revoke;
mod sessions;
pub(super) mod usage;

/// The live turn the session's run is on.
pub(super) const TEST_TURN: &str = "turn-1";

/// A session live in the composed driver and its run, running on [`TEST_TURN`] unless the session
/// opened idle or on turns of its own.
pub(super) struct LiveCodexSession {
    pub(super) driver: CodexDriver,
    pub(super) session_id: SessionId,
    pub(super) run_id: RunId,
    pub(super) binding_id: RuntimeBindingId,
    pub(super) scripted: ScriptedCodexService,
    pub(super) queue: Arc<RecordedQueue>,
    /// Where the questions card registers, which no test registers until it asks a question.
    pub(super) questions: Arc<PortRegistration<Arc<dyn QuestionPort>>>,
    /// The run engine and its dispatch, which record each call the driver makes.
    pub(super) engine: Arc<RecordingRunEngine>,
}

/// The binding store the driver writes, holding the database its file is in for as long as the
/// driver holds the store.
struct DatabaseHeldBindings {
    store: Arc<RuntimeBindingStore>,
    _database: Arc<TestDatabase>,
}

// What the live turn's eventual end must settle.
enum TurnState {
    Running,
    Retriable,
    RecoveredPause,
}

impl LiveCodexSession {
    /// The session with `steers` sent into its turn and not yet echoed.
    pub(super) async fn start(steers: &[QueueItemId]) -> Self {
        Self::open(None, &[TEST_TURN], steers, TurnState::Running).await
    }

    /// The session with `steers` sent into its turn and not yet echoed, and the turn's input
    /// kept, so a faster-model retry can stop the turn and send that input again.
    pub(super) async fn retriable(steers: &[QueueItemId]) -> Self {
        Self::open(None, &[TEST_TURN], steers, TurnState::Retriable).await
    }

    /// The session with its run open on each of `turns`, none of them started yet.
    pub(super) async fn on_turns(turns: &[&str]) -> Self {
        Self::open(None, turns, &[], TurnState::Running).await
    }

    /// The session with no turn running, its run bound but not started.
    pub(super) async fn idle() -> Self {
        Self::open(None, &[], &[], TurnState::Running).await
    }

    /// The session on `scripted`'s service, which the driver's registry holds as the daemon's
    /// stop finds it, its run open on each of `turns`.
    pub(super) async fn on_held_service(scripted: ScriptedCodexService, turns: &[&str]) -> Self {
        Self::open(Some(scripted), turns, &[], TurnState::Running).await
    }

    // The session on `held`'s service, which the driver's registry holds, or else on a scripted
    // service of its own; its run open on each of `turns` with `steers` unechoed in [`TEST_TURN`].
    async fn open(
        held: Option<ScriptedCodexService>,
        turns: &[&str],
        steers: &[QueueItemId],
        state: TurnState,
    ) -> Self {
        let is_held = held.is_some();
        let scripted = held.unwrap_or_else(start_scripted_codex_service);
        let database = Arc::new(TestDatabase::new(schema_parts()));
        let engine = Arc::new(RecordingRunEngine::default());
        let session_id = new_session_id();
        let agent_id = new_agent_id();
        let mut services = codex_test_driver_services();
        // The retry's fork points the run's binding at the conversation it moves onto.
        let bindings = Arc::new(open_store(&database).await);
        services.runtime_bindings = Arc::new(DatabaseHeldBindings {
            store: Arc::clone(&bindings),
            _database: Arc::clone(&database),
        });
        let queue = Arc::new(RecordedQueue::default());
        let ports = &services.ports;
        assert!(ports.run_engine.register(Arc::clone(&engine) as _).is_ok());
        assert!(
            ports
                .inbound_dispatch
                .register(Arc::clone(&engine) as _)
                .is_ok()
        );
        let daemon_turn_bindings = Arc::new(TestDaemonTurnBindings::new(
            agent_id,
            Arc::clone(&services.execution_postures),
        ));
        assert!(
            ports
                .daemon_turn_bindings
                .register(daemon_turn_bindings.clone())
                .is_ok()
        );
        assert!(ports.message_taken.register(queue.clone()).is_ok());
        assert!(
            ports
                .session_message_readings
                .register(queue.clone())
                .is_ok()
        );
        assert!(ports.message_refused.register(queue.clone()).is_ok());
        assert!(ports.message_given_back.register(queue.clone()).is_ok());
        assert!(ports.continue_given_back.register(queue.clone()).is_ok());
        let questions = Arc::clone(&ports.questions);
        let mut driver = CodexDriver::new(&services);
        if is_held {
            // Before the driver composes, whose parts dial through the registry.
            driver.registry = CodexServiceRegistry::holding(&scripted);
        }
        let parts = Arc::clone(driver.parts().expect("the driver composes"));

        let run_id = new_run_id();
        // The run's own binding, whose stored set a switch of its tool servers writes.
        let binding_id = bindings
            .create(CreateRuntimeBindingInput {
                run_id,
                provider_name: DESCRIPTOR.provider_id(),
                ..binding_input(
                    spawn_config_on(test_provider_account_id()),
                    spawned_build("0.130.0", "/opt/codex/bin"),
                )
            })
            .await
            .expect("the binding is recorded")
            .id;
        parts.run_routes.bind_run_delivery(
            run_id,
            CodexRunBinding {
                session_id,
                binding_id: binding_id.clone(),
                agent_id,
                step_bound: None,
            },
        );

        let (inbound, receiver) = codex_session_inbound(session_id);
        parts
            .slots
            .claim_establishing(session_id)
            .await
            .expect("the session's slot is free")
            .install(inbound.clone());
        let (mut record, routing) =
            open_test_record(&scripted, session_id, agent_id, inbound, &parts.delivery).await;
        daemon_turn_bindings
            .admit(session_id, run_id, record.running_posture())
            .await;
        // As the run's turn start adopts its binding.
        record.binding_id = Some(binding_id.clone());
        for turn_id in turns {
            record.add_active_turn((*turn_id).to_owned(), run_id);
        }
        if !turns.is_empty() {
            parts.run_routes.bind_run(run_id, session_id);
        }
        if !steers.is_empty() {
            let unechoed = record
                .unechoed_steers_by_turn_id
                .entry(TEST_TURN.to_owned())
                .or_default();
            for steer in steers {
                let _receipt = unechoed.register(*steer, CodexSteerContent::Message);
            }
        }
        if matches!(state, TurnState::RecoveredPause) {
            record
                .paused_run_id_by_interrupted_turn_id
                .insert(TEST_TURN.to_owned(), run_id);
        }
        if matches!(state, TurnState::Retriable) {
            record.delivery.safety_hold_run_by_turn_id.insert(
                TEST_TURN.to_owned(),
                (
                    crate::delivery::rows::CodexRowRun {
                        session_id,
                        run_id,
                        agent_id,
                        binding_id: binding_id.clone(),
                    },
                    Some(
                        sidekicks_contracts::agent::definition::binding::ProviderToken::new(
                            "gpt-5-fast".to_owned(),
                        )
                        .expect("a model token"),
                    ),
                ),
            );
            // As the turn's start keeps what it sent and its place in the conversation.
            record.turn_boundaries.push(TEST_TURN.to_owned());
            record.turn_input_by_turn_id.insert(
                TEST_TURN.to_owned(),
                CodexTurnInput {
                    grants: Vec::new(),
                    opening_mode: None,
                    messages: vec![CodexTurnMessage {
                        text: "Fix the build.".to_owned(),
                        skills: Vec::new(),
                        attachments: Vec::new(),
                    }],
                    client_message_ids: vec!["message-1".to_owned()],
                    output_speed_for_turn: None,
                    model: "gpt-5.5".to_owned(),
                },
            );
        }
        let intake = CodexSessionIntake::new(
            record,
            routing,
            Arc::clone(&parts),
            CodexContextStart::FirstRequest,
        );
        driver
            .tasks
            .spawn(intake.run(receiver, CodexRoutedFrames::default()));
        Self {
            driver,
            session_id,
            run_id,
            binding_id,
            scripted,
            queue,
            questions,
            engine,
        }
    }
}

impl RuntimeBindingWriter for DatabaseHeldBindings {
    fn rebind(
        &self,
        rebind: RuntimeBindingRebind,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        self.store.rebind(rebind)
    }

    fn keep_recovery_data(
        &self,
        binding_id: RuntimeBindingId,
        runtime_metadata: Map<String, Value>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        self.store.keep_recovery_data(binding_id, runtime_metadata)
    }

    fn move_account(
        &self,
        bindings: RuntimeBindingMove,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAccountId>, Box<dyn Error + Send + Sync>>> {
        RuntimeBindingWriter::move_account(&*self.store, bindings, provider_account_id)
    }

    fn replace_tool_servers(
        &self,
        run_id: RunId,
        tool_servers: Vec<SessionToolServer>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        RuntimeBindingWriter::replace_tool_servers(&*self.store, run_id, tool_servers)
    }
}

/// The person's own Codex folder the driver of [`driver_on_codex_folder`] runs on, under its
/// folder.
const CODEX_FOLDER_NAME: &str = "codex-home";

/// A driver whose person's own Codex folder is `codex-home` under `folder`, its Codex command a
/// stand-in that fails at once with nothing printed, so a service it launches never answers; with
/// the services it was built on. `folder` is a `short_socket_folder`, so a socket's path in it
/// fits the system's limit.
pub(super) fn driver_on_codex_folder(folder: &Path) -> (CodexDriver, DriverServices) {
    let codex_home = folder.join(CODEX_FOLDER_NAME);
    let programs = folder.join("bin");
    for made in [&codex_home, &programs, &folder.join("data")] {
        std::fs::create_dir_all(made).expect("a test folder is made");
    }
    // Found first on the search path as Codex's command.
    write_failing_codex(&programs);
    let mut services = codex_test_driver_services();
    services.data_folder = folder.join("data");
    services.home_folder = folder.join("home");
    let login = sidekicks_platforms::LoginEnvironmentSender::new(Arc::from([]));
    services.base_environment = sidekicks_platforms::LoginEnvironment::new(&login);
    let driver = CodexDriver::new(&services);
    // Both the command and the person's own home become available after construction.
    drop(login.send_replace(Arc::from([
        (
            DESCRIPTOR.credential_home_environment_names[0].to_owned(),
            codex_home.display().to_string(),
        ),
        ("PATH".to_owned(), programs.display().to_string()),
    ])));
    (driver, services)
}

/// Listens on the home socket of the Codex folder of [`driver_on_codex_folder`] under `folder`
/// as a service the person started, with no conversation loaded, so a start there joins it.
pub(super) fn listen_on_codex_folder(folder: &Path) {
    let socket = home_socket_path(&folder.join(CODEX_FOLDER_NAME));
    std::fs::create_dir_all(socket.parent().expect("the socket has a folder"))
        .expect("the socket's folder is made");
    let listener = bind_socket_listener(&socket).expect("the test service listens");
    tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            tokio::spawn(answer_as_codex_service(
                stream,
                StandInReplies::default(),
                |_request| {},
            ));
        }
    });
}

/// The composed driver on the test's one account whose registry holds `scripted`'s service, every
/// session running in `folder`'s `work`, its runs on a recording engine.
pub(super) fn driver_holding(scripted: &ScriptedCodexService, folder: &Path) -> CodexDriver {
    let engine = Arc::new(RecordingRunEngine::default());
    let mut services = codex_test_driver_services();
    let one_folder = Arc::new(OneFolder(folder.join("work")));
    services
        .ports
        .spawn_contexts
        .register(Arc::clone(&one_folder) as _)
        .expect("the spawn contexts register once");
    services
        .ports
        .provider_accounts
        .register(Arc::new(one_folder.accounts()))
        .expect("the provider accounts register once");
    services.execution_postures = Arc::new(ExecutionPostureService::new(
        folder,
        folder.join("session-token"),
    ));
    let ports = &services.ports;
    assert!(ports.run_engine.register(Arc::clone(&engine) as _).is_ok());
    assert!(ports.inbound_dispatch.register(engine as _).is_ok());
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
    let mut driver = CodexDriver::new(&services);
    driver.registry = CodexServiceRegistry::holding(scripted);
    driver
}

/// Answers what stopping a turn sends, a close's or an interrupt's: an interrupt, with the end of
/// the turn it names as Codex sends it on the abort, the running-command list as empty, and the
/// rest with nothing.
pub(super) fn answer_stopping_request(script: &ScriptedService, sent: &Value) {
    match sent["method"].as_str() {
        Some("turn/interrupt") => {
            script.answer(sent, &json!({}));
            let turn_id = sent["params"]["turnId"]
                .as_str()
                .expect("an interrupt names its turn");
            script.send(&turn_completed(TEST_THREAD, turn_id, "interrupted"));
        }
        Some("thread/backgroundTerminals/list") => {
            script.answer(sent, &json!({"data": [], "nextCursor": null}));
        }
        _ => script.answer(sent, &json!({})),
    }
}

/// One run of the person's `userPromptSubmit` hook handler `handler` on a prompt of the test
/// turn, ending `status` with `words`.
pub(super) fn prompt_hook_completed(handler: &str, status: &str, words: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "hook/completed",
        "params": {
            "threadId": TEST_THREAD,
            "turnId": TEST_TURN,
            "run": {
                "id": format!("user-prompt-submit:{handler}:/hooks.json"),
                "eventName": "userPromptSubmit",
                "status": status,
                "entries": if words.is_empty() { json!([]) } else { json!([{"text": words}]) },
            },
        },
    })
}
