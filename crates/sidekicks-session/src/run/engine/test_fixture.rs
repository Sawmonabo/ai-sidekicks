//! What the session's tests and other crates' tests share: an engine over a test database, with
//! no driver or the drivers a test gives it, a resolver of its runs' choices, a stand-in for the
//! open sessions' postures, the running runs and events they seed, a read of a run's stored state,
//! and the turn starts they run, a start held in its driver among them.

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use rusqlite::params;
use serde_json::json;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::test_registry::test_driver_services;
use sidekicks_provider::run::posture::{ExecutionPostureService, compose_execution_posture};
use sidekicks_provider::run::start_request::DriverStep;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_workspace::run_setup_gates::RunSetupGate;
use tokio::sync::oneshot;

use crate::plan_holds::{NoPlanHolds, PlanHolds};
use crate::run::engine::{RUN_ENGINE_STATEMENT_CAPACITY, RunEngine, RunEngineDeps};
use crate::run::provider_choice::held::HeldChoiceAnswers;
use crate::run::provider_choice::{PROVIDER_CHOICE_STATEMENT_CAPACITY, ProviderChoiceResolver};
#[cfg(test)]
use crate::run::restart::read_is_run_stopping;
use crate::run::session_posture::SessionPostureSource;
use crate::run::start_request::RunTurnStart;

/// The machine's device a test engine records as the actor of what the machine itself does.
pub const TEST_MACHINE_DEVICE: &str = "machine-device";

impl RunEngine {
    /// Share the engine's setup gate with provider sessions that deliver its runs.
    pub fn test_execution_postures(&self) -> Arc<ExecutionPostureService> {
        Arc::clone(&self.execution_postures)
    }
}

/// An engine on `database`, appending through `event_log`, with no registered driver, no
/// interventions service, no plan holds and its posture files under `home`; a test makes the
/// tables its runs need.
pub fn test_engine(
    database: &TestDatabase,
    event_log: Arc<EventLogService>,
    home: &Path,
) -> Arc<RunEngine> {
    test_engine_with(database, event_log, home, Arc::new(NoPlanHolds), Vec::new())
}

/// [`test_engine`] whose runs' ends read and reopen the plans `plan_holds` holds, with
/// `setup_gates` registered after the posture gate, in order.
pub fn test_engine_with(
    database: &TestDatabase,
    event_log: Arc<EventLogService>,
    home: &Path,
    plan_holds: Arc<dyn PlanHolds>,
    setup_gates: Vec<Arc<dyn RunSetupGate>>,
) -> Arc<RunEngine> {
    let providers = Arc::new(ProviderRegistry::register_from(
        &[],
        &test_driver_services(),
    ));
    build_test_engine(
        database,
        event_log,
        home,
        plan_holds,
        setup_gates,
        providers,
    )
}

/// [`test_engine`] whose runs reach their drivers through `providers`, with `setup_gates`
/// registered after the posture gate, in order.
pub fn test_engine_on(
    database: &TestDatabase,
    event_log: Arc<EventLogService>,
    home: &Path,
    providers: Arc<ProviderRegistry>,
    setup_gates: Vec<Arc<dyn RunSetupGate>>,
) -> Arc<RunEngine> {
    build_test_engine(
        database,
        event_log,
        home,
        Arc::new(NoPlanHolds),
        setup_gates,
        providers,
    )
}

// The engine every test engine is: its parts over `database`, its posture files under `home`.
fn build_test_engine(
    database: &TestDatabase,
    event_log: Arc<EventLogService>,
    home: &Path,
    plan_holds: Arc<dyn PlanHolds>,
    setup_gates: Vec<Arc<dyn RunSetupGate>>,
    providers: Arc<ProviderRegistry>,
) -> Arc<RunEngine> {
    let deps = RunEngineDeps {
        pool: Arc::new(DatabaseReadPool::new(
            database.path(),
            RUN_ENGINE_STATEMENT_CAPACITY,
        )),
        read_damaged_from_sequence: Arc::new(|_: &SessionId| None),
        event_log,
        execution_postures: Arc::new(ExecutionPostureService::new(
            home,
            home.join("session-token"),
        )),
        providers,
        plan_holds,
        held_choice_answers: Arc::new(HeldChoiceAnswers::default()),
        live_settings: tokio::sync::watch::channel(MachineSettings::default()).1,
        machine_device_id: DeviceId::new(TEST_MACHINE_DEVICE.to_owned())
            .expect("the test names a device"),
    };
    Arc::new_cyclic(|this| {
        let mut engine = RunEngine::new(deps, this.clone());
        for gate in setup_gates {
            engine.register_setup_gate(gate);
        }
        engine
    })
}

/// A resolver of the choices `engine`'s runs wait on, reading `database`, holding its answers in
/// the store `engine`'s run ends read, with no registered driver.
pub fn test_choices(
    database: &TestDatabase,
    engine: &Arc<RunEngine>,
) -> Arc<ProviderChoiceResolver> {
    Arc::new(ProviderChoiceResolver::new(
        Arc::new(DatabaseReadPool::new(
            database.path(),
            PROVIDER_CHOICE_STATEMENT_CAPACITY,
        )),
        Arc::clone(engine),
        Arc::new(ProviderRegistry::register_from(
            &[],
            &test_driver_services(),
        )),
        Arc::clone(engine.held_choice_answers()),
    ))
}

/// A stand-in for the open sessions' postures: every session reads as open at the one posture the
/// test last moved it to, and none reads as open before the first move.
#[derive(Default)]
pub struct TestSessionPostures {
    posture: Mutex<Option<ExecutionPosture>>,
}

impl TestSessionPostures {
    /// Has every session read as open at `posture` from now on.
    pub fn move_to(&self, posture: ExecutionPosture) {
        *lock(&self.posture) = Some(posture);
    }
}

impl SessionPostureSource for TestSessionPostures {
    fn opened_execution_posture(&self, _session_id: &SessionId) -> Option<ExecutionPosture> {
        lock(&self.posture).clone()
    }
}

/// Writes `run_id` of `session_id` at version 1 in `state`, its stored word.
pub fn insert_run(database: &TestDatabase, session_id: SessionId, run_id: RunId, state: &str) {
    let connection = database.reader();
    connection
        .execute(
            "INSERT INTO runs (run_id, session_id, state, run_version)
             VALUES (?1, ?2, ?3, 1)",
            params![run_id.text().as_str(), session_id.text().as_str(), state],
        )
        .expect("the test writes the run");
}

/// Records a queued run for an agent on the test provider account.
pub fn queue_on_test_account(
    database: &TestDatabase,
    session_id: SessionId,
    agent_id: &AgentId,
    run_id: RunId,
    sequence: i64,
) {
    let queued = SessionEventType::AgentRunQueued;
    database
        .reader()
        .execute(
            "INSERT INTO session_events (id, session_id, sequence, occurred_at, monotonic_ns,
               category, type, payload, run_id, run_version)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, 1)",
            params![
                mint_uuid_v7().to_string(),
                session_id.text().as_str(),
                sequence,
                WireInstant::now().as_str(),
                queued.category().as_str(),
                queued.as_str(),
                json!({
                    "runId": run_id.text().as_str(),
                    "agentId": agent_id.text().as_str(),
                    "admittedProviderAccountId": test_provider_account_id().as_str(),
                })
                .to_string(),
                run_id.text().as_str(),
            ],
        )
        .expect("the test queues the run");
}

/// Appends `event` to the log of `session_id` through `engine`.
pub async fn append(engine: &RunEngine, session_id: SessionId, event: &SessionEvent) {
    engine
        .append(
            SessionEventDraft::of_session(session_id, event).expect("the event passes its checks"),
            Vec::new(),
            Vec::new(),
            None,
        )
        .await
        .expect("the test's event is appended");
}

/// The run's stored state and version.
pub fn stored_run_state(database: &TestDatabase, run_id: &RunId) -> (String, i64) {
    database
        .reader()
        .query_row(
            "SELECT state, run_version FROM runs WHERE run_id = ?1",
            [run_id.text().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the test reads the run's row")
}

/// A read-only turn in a plain project, started by `start_driver` and interrupted at once.
pub fn turn_start(
    run_id: RunId,
    start_driver: impl Fn() -> DriverStep + Send + Sync + 'static,
) -> RunTurnStart {
    let posture = compose_execution_posture(PermissionLevel::Readonly, None);
    RunTurnStart {
        run_id,
        workspace_id: None,
        parent_run: None,
        execution_posture: posture.clone(),
        start_driver: Box::new(move || {
            let posture = posture.clone();
            let started = start_driver();
            async move { started.await.map(|()| posture) }.boxed()
        }),
        interrupt_driver: Box::new(|| async { Ok(()) }.boxed()),
    }
}

/// A driver start that is held once it begins: the start, which reports on the receiver that it
/// began and then waits until the sender releases it. It starts one turn.
pub fn held_driver() -> (
    impl Fn() -> DriverStep + Send + Sync + 'static,
    oneshot::Receiver<()>,
    oneshot::Sender<()>,
) {
    let (driver_started, driver_has_started) = oneshot::channel::<()>();
    let (release_driver, driver_released) = oneshot::channel::<()>();
    let held = Mutex::new(Some((driver_started, driver_released)));
    let start_driver = move || {
        let (started, released) = held
            .lock()
            .expect("the test's driver is not poisoned")
            .take()
            .expect("the driver starts one turn");
        async move {
            started
                .send(())
                .expect("the test waits for the driver's start");
            released.await?;
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        }
        .boxed()
    };
    (start_driver, driver_has_started, release_driver)
}

/// The run's stored parent, `None` for a run with none.
#[cfg(test)]
pub(crate) fn parent_of(database: &TestDatabase, run_id: &RunId) -> Option<String> {
    database
        .reader()
        .query_row(
            "SELECT parent_run_id FROM runs WHERE run_id = ?1",
            [run_id.text().as_str()],
            |row| row.get(0),
        )
        .expect("the test reads the run's row")
}

/// Whether a stop wins over `run_id`, read as a restart's caller reads it before any run of the
/// session settles.
#[cfg(test)]
pub(crate) fn is_run_stopping(database: &TestDatabase, run_id: &RunId) -> bool {
    read_is_run_stopping(&database.reader(), run_id).expect("the test reads the run's stops")
}

/// Ends `run_id` `stopped` in the database at `path`, as an end landing beside the engine's
/// writes.
#[cfg(test)]
pub(crate) fn end_run_aside(path: &Path, run_id: &RunId) {
    rusqlite::Connection::open(path)
        .and_then(|connection| {
            connection.execute(
                "UPDATE runs SET state = 'stopped', run_version = run_version + 1
                 WHERE run_id = ?1",
                params![run_id.text().as_str()],
            )
        })
        .expect("the test ends the run");
}

/// Set the fixture run to an exact state and version as a write beside the engine.
#[cfg(test)]
pub(crate) fn set_run(connection: &rusqlite::Connection, run_id: RunId, state: &str, version: i64) {
    connection
        .execute(
            "UPDATE runs SET state = ?2, run_version = ?3 WHERE run_id = ?1",
            params![run_id.text().as_str(), state, version],
        )
        .expect("the test moves the run");
}

/// Has `driver`'s one resume move the run the returned slot names to `state` at version 2, as a
/// write landing beside the engine's while the provider takes the resume, then take the resume.
/// The test fills the slot with the run's database and id once they exist.
#[cfg(test)]
pub(crate) fn move_run_under_the_resume(
    driver: &mut sidekicks_provider::driver::contract::MockProviderDriver,
    state: &'static str,
) -> Arc<Mutex<Option<(std::path::PathBuf, RunId)>>> {
    let slot: Arc<Mutex<Option<(std::path::PathBuf, RunId)>>> = Arc::default();
    let named = Arc::clone(&slot);
    driver.expect_resume_run().times(1).returning(move |_| {
        let (path, run_id) = named
            .lock()
            .expect("the run reads")
            .clone()
            .expect("the test names its run");
        let connection = rusqlite::Connection::open(path).expect("the test opens the run database");
        set_run(&connection, run_id, state, 2);
        futures::FutureExt::boxed(async {
            Ok(sidekicks_provider::driver::run_control::ResumeRunOutcome::default())
        })
    });
    slot
}
