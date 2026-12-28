//! The recovery pass's test fixture: a test database whose event log refuses writes as the
//! pass's recovery state says, with a projection that folds `session.pinned` and writes nothing and
//! one that folds a skipped range through the runs projection's fold and clears no row, so a stale
//! session's runs stand as the test wrote them and one broken row damages its history, and provider
//! sessions that resume a session's conversation through the drivers a test gives, each resume's
//! runs settled through recovery's own finalize, and the message a test queues for a run.

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::params;
use serde_json::{Value, json};
use sidekicks_approval::permission_asks::{PermissionAsks, PermissionAsksDeps};
use sidekicks_approval::permission_check::test_fixture::test_permission_check;
use sidekicks_approval::run_blocking::ApprovalRunEnd;
use sidekicks_approval::service::test_fixture::test_approval_service;
use sidekicks_artifact::plans::service::PlansService;
use sidekicks_artifact::plans::store::StoredPlanHolds;
use sidekicks_artifact::test_store::ArtifactTestStore;
use sidekicks_contracts::approval::ApprovalRequestId;
use sidekicks_contracts::event::envelope::EventEnvelope;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_mcp::client::McpClient;
use sidekicks_mcp::client::dispatch::McpToolDispatch;
use sidekicks_mcp::client::dispatch::restart_sweep::McpRestartSweep;
use sidekicks_platforms::{Spawner, harness_test_name, pass_through_start};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::{
    new_agent_id, registry_of_first_providers, test_driver_services,
};
use sidekicks_provider::runtime_binding::store::RuntimeBindingStore;
use sidekicks_provider::runtime_binding::test_store::{bind_resumable, test_provider_account_id};
use sidekicks_queue::delivery::QueueDelivery;
use sidekicks_queue::delivery::test_fixture::test_delivery;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_queue::provider_session::resumed_runs::ResumedRunsIngress;
use sidekicks_queue::provider_session::test_opening::{
    OrphanedAnswersStandIn, test_provider_sessions,
};
use sidekicks_session::agents::projection::test_fixture::{binding, project, session_created};
use sidekicks_session::directory::projection::SessionDirectoryProjection;
use sidekicks_session::interventions::service::test_fixture::test_intervention_service;
use sidekicks_session::questions::service::QuestionsService;
use sidekicks_session::queue_store::QueueItemBody;
use sidekicks_session::queue_store::test_items::{insert_item, words};
use sidekicks_session::readings::OpenSessions;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::engine::test_fixture::{insert_run, test_engine_with};
use sidekicks_session::run::live_count::count_live_runs_after_commits;
use sidekicks_session::run::projection::RunsProjection;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_session::service::SessionService;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::damage::DatabaseDamageWatch;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::statement::{DATABASE_NOW_SQL, WriteStatement};
use sidekicks_store::database::writer::test_file::{
    TestDatabase, insert_test_event, session_event_row, test_run_id, test_session_id,
};
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use sidekicks_store::events::log_service::test_fixture::TestLog;
use sidekicks_store::events::log_service::{
    EVENT_LOG_STATEMENT_CAPACITY, EventLogService, EventLogServiceDependencies,
};
use sidekicks_store::events::projection::{
    ProjectionContradiction, SessionProjection, SessionProjectionFold,
};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_store::events::session::skipped_ranges::DAMAGED_EVENTS_SKIPPED_TYPE;
use sidekicks_workspace::run_setup_gates::RunSetupGate;
use tempfile::TempDir;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::damaged_history::{
    DamagedHistory, DamagedHistoryDeps, SessionDeletePurge, SessionDeletePurgeError,
    SessionDeletion,
};
use crate::database_file::copy::{DATABASE_COPY_MODE, DatabaseFileCopier};
use crate::projection_rebuild::{ProjectionRebuildService, mark_stale_statement};
use crate::restart_settle::{RestartSettle, RestartSettleDeps};
use crate::resumed_runs::{ResumedRunsFinalize, ResumedRunsFinalizeDeps};
use crate::session_write_refusal::refuse_session_write;
use crate::startup::{StartupRecovery, StartupRecoveryDeps};
use crate::status::RecoveryStatusTracker;
use crate::stop_intent::StopIntentFile;

// Statements every pool of the pass caches; a cache size, not a bound on what runs.
const TEST_STATEMENT_CAPACITY: usize = 64;

/// The test the pass's database copy runs as.
const COPY_STAND_IN: &str = "a_database_copy_stand_in_copies_its_file";

// The `database copy` mode's stand-in: copies the source the mode's arguments name to their copy's
// path, as the mode does.
#[test]
#[ignore = "run only as the database copy the pass's repair starts"]
fn a_database_copy_stand_in_copies_its_file() {
    let arguments: Vec<_> = std::env::args_os().collect();
    let mode_end = arguments
        .windows(2)
        .position(|pair| pair[0] == DATABASE_COPY_MODE[0] && pair[1] == DATABASE_COPY_MODE[1])
        .expect("the copy is started in the database copy mode")
        + DATABASE_COPY_MODE.len();
    let [source, destination] = &arguments[mode_end..] else {
        panic!("the copy names its source and its copy's path: {arguments:?}");
    };
    fs::copy(source, destination).expect("the stand-in copies the file");
}

// Folds `session.pinned` and writes no row, so a rebuild leaves the test's rows as they stand.
struct PinnedEvents;

impl SessionProjection for PinnedEvents {
    fn name(&self) -> &'static str {
        "pinned events"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &[SessionEventType::SessionPinned]
    }

    fn clear_statements(&self, _session_id: &SessionId) -> Vec<WriteStatement> {
        Vec::new()
    }

    fn fold(&self, _session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        Box::new(PinnedEvents)
    }
}

impl SessionProjectionFold for PinnedEvents {
    fn apply(
        &mut self,
        _envelope: &EventEnvelope,
        _event: &SessionEvent,
        _statements: &mut Vec<WriteStatement>,
    ) -> Result<(), ProjectionContradiction> {
        Ok(())
    }
}

// Folds a skipped range through the runs projection's own fold and clears no row, so a skip moves
// the test's live runs past the run versions it skipped while runs written without a queued event
// stand.
struct SkippedRunVersions;

// The skip's type as the runs projection subscribes to it, so the fixture folds a skip only while
// the runs projection does.
static SKIPPED_RUN_VERSION_TYPES: LazyLock<Vec<SessionEventType>> = LazyLock::new(|| {
    RunsProjection
        .event_types()
        .iter()
        .copied()
        .filter(|event_type| *event_type == DAMAGED_EVENTS_SKIPPED_TYPE)
        .collect()
});

impl SessionProjection for SkippedRunVersions {
    fn name(&self) -> &'static str {
        "skipped run versions"
    }

    fn event_types(&self) -> &[SessionEventType] {
        &SKIPPED_RUN_VERSION_TYPES
    }

    fn clear_statements(&self, _session_id: &SessionId) -> Vec<WriteStatement> {
        Vec::new()
    }

    fn fold(&self, session_id: &SessionId) -> Box<dyn SessionProjectionFold> {
        RunsProjection.fold(session_id)
    }
}

/// A purge that removes nothing and keeps each session it was asked to purge, with why, in order;
/// once told, it refuses each as one that left the states its deletion takes.
#[derive(Default)]
pub(crate) struct RecordedPurges {
    /// The sessions asked for, each with why it was deleted.
    pub(crate) deletions: Mutex<Vec<(SessionId, SessionDeletion)>>,
    /// Whether each purge is refused as [`SessionDeletePurgeError::NotDeletable`].
    pub(crate) is_refusing: AtomicBool,
}

impl SessionDeletePurge for RecordedPurges {
    fn purge_deleted_session(
        &self,
        session_id: SessionId,
        deletion: SessionDeletion,
    ) -> BoxFuture<'_, Result<(), SessionDeletePurgeError>> {
        self.deletions
            .lock()
            .expect("no purge panics while it records")
            .push((session_id, deletion));
        let is_refusing = self.is_refusing.load(Ordering::SeqCst);
        async move {
            if is_refusing {
                Err(SessionDeletePurgeError::NotDeletable)
            } else {
                Ok(())
            }
        }
        .boxed()
    }
}

/// The store with its seeded session and running run, the services the pass settles through, the
/// recovery state the event log refuses by, and the writer's count of live runs.
pub(crate) struct PassFixture {
    /// The store, its session and its running run.
    pub(crate) store: ArtifactTestStore,
    /// The run engine every settle goes through.
    pub(crate) engine: Arc<RunEngine>,
    /// The recovery state the event log refuses by.
    pub(crate) status: Arc<RecoveryStatusTracker>,
    /// The writer's count of live runs.
    pub(crate) live_runs: watch::Receiver<u32>,
    /// The data folder the store's files are copied aside into.
    pub(crate) data_folder: TempDir,
    /// The purges damaged history asked for.
    pub(crate) purges: Arc<RecordedPurges>,
    /// The followers each committed write is published to.
    pub(crate) followers: Arc<SessionEventFollowers>,
    /// The resume of each session's conversation through the fixture's drivers.
    provider_sessions: Arc<ProviderSessions>,
    /// The same message hands at resume and at stop.
    delivery: QueueDelivery,
    /// The fixture's drivers, by the providers the table lists first.
    providers: Arc<ProviderRegistry>,
    /// The runtime bindings a test records a session's conversation in.
    bindings: Arc<RuntimeBindingStore>,
    /// Whether a rebuild also rebuilds each session's directory row.
    is_directory_rebuilt: bool,
    _home: TempDir,
}

impl PassFixture {
    /// The fixture over a fresh database, with no provider to resume a conversation on.
    pub(crate) async fn new() -> Self {
        Self::over_drivers(Vec::new()).await
    }

    /// The fixture over a fresh database, whose rebuilds also rebuild each session's directory
    /// row from its log.
    pub(crate) async fn rebuilding_the_directory() -> Self {
        Self {
            is_directory_rebuilt: true,
            ..Self::new().await
        }
    }

    /// The fixture over a fresh database, a session's conversation resumed on the table's first
    /// providers in its order, each answered by one of `drivers`.
    pub(crate) async fn over_drivers(drivers: Vec<Arc<dyn ProviderDriver>>) -> Self {
        let database = TestDatabase::new(
            sidekicks_approval::schema::schema_parts()
                .with_parts(sidekicks_artifact::plans::schema::schema_parts())
                .with_parts(sidekicks_workflow::schema::schema_parts())
                .with_parts(sidekicks_session::checkpoints::schema::schema_parts())
                .with_parts(sidekicks_session::agents::schema::schema_parts())
                .with_parts(sidekicks_session::agent_tree::schema::schema_parts()),
        );
        let status = Arc::new(RecoveryStatusTracker::new());
        let (after_commit, live_runs) = count_live_runs_after_commits();
        let writer = Arc::new(
            DatabaseWriter::open(
                database.opener(),
                DatabaseWriterOptions {
                    after_commits: vec![after_commit],
                    ..DatabaseWriterOptions::default()
                },
            )
            .await
            .expect("the writer opens its database"),
        );
        let followers = Arc::new(SessionEventFollowers::default());
        let refusing = Arc::clone(&status);
        let damaged_reads = Arc::clone(&status);
        let service = Arc::new(EventLogService::new(EventLogServiceDependencies {
            writer: Arc::clone(&writer),
            pool: Arc::new(DatabaseReadPool::new(
                database.path(),
                EVENT_LOG_STATEMENT_CAPACITY,
            )),
            followers: Arc::clone(&followers),
            projection_statements: None,
            refuse_session_write: Some(Box::new(move |session_id, write| {
                refuse_session_write(&refusing, session_id, write)
            })),
            read_damaged_from_sequence: Some(Arc::new(move |session_id: &SessionId| {
                damaged_reads.read_damaged_from_sequence(session_id)
            })),
        }));
        let log = TestLog {
            writer,
            followers: Arc::clone(&followers),
            service,
        };
        let store = ArtifactTestStore::open_on(database, log);
        let home = tempfile::tempdir().expect("the test makes a home folder");
        // Its cancels never move a run, so its holds reach no engine.
        let (run_end_approvals, _run_holds) = test_approval_service(
            &store.database,
            Arc::clone(&store.event_log),
            Arc::clone(&store.appender),
            Arc::clone(&store.writer),
            Weak::new(),
        );
        let permission_check = test_permission_check(
            &store.database.path(),
            &store.appender,
            &store.writer,
            &run_end_approvals,
            home.path(),
            None,
        );
        let permission_asks = Arc::new(PermissionAsks::new(PermissionAsksDeps {
            reads: Arc::clone(&store.reads),
            approvals: Arc::clone(&run_end_approvals),
            check: permission_check.check,
            rules: permission_check.rules,
            providers: Arc::new(ProviderRegistry::register_from(
                &[],
                &test_driver_services(),
            )),
        }));
        let engine = test_engine_with(
            &store.database,
            Arc::clone(&store.event_log),
            home.path(),
            Arc::new(StoredPlanHolds),
            vec![
                Arc::new(ApprovalRunEnd::new(run_end_approvals, permission_asks))
                    as Arc<dyn RunSetupGate>,
            ],
        );
        let data_folder = tempfile::tempdir().expect("the test makes a data folder");
        let bindings = Arc::new(RuntimeBindingStore::new(
            Arc::clone(&store.reads),
            Arc::clone(&store.writer),
        ));
        let providers = Arc::new(registry_of_first_providers(drivers));
        let (provider_sessions, delivery) =
            resuming_provider_sessions(&store, &engine, &providers, &status);
        Self {
            store,
            engine,
            status,
            live_runs,
            data_folder,
            purges: Arc::new(RecordedPurges::default()),
            followers,
            provider_sessions,
            delivery,
            providers,
            bindings,
            is_directory_rebuilt: false,
            _home: home,
        }
    }

    /// The pass over the fixture's services, moving `status`, with a questions service that holds
    /// no request, as a restart's holds none.
    pub(crate) fn pass(&self, status: Arc<RecoveryStatusTracker>) -> StartupRecovery {
        let store = &self.store;
        let services = self.services(Arc::clone(&status));
        // The withdrawal reaches no driver, so the questions service needs none.
        let questions = Arc::new(QuestionsService::new(
            Arc::clone(&store.appender),
            Arc::clone(&services.reads),
            Arc::clone(&store.writer),
            Arc::clone(&self.engine),
            Arc::new(ProviderRegistry::register_from(
                &[],
                &test_driver_services(),
            )),
        ));
        // No receipt is in flight, so the sweep asks no question and reaches no server.
        let mcp_client = McpClient::new(
            Arc::new(PortRegistration::new("questions")),
            ReleaseVersion::new("0.0.0".to_owned()).expect("a release version"),
        )
        .expect("the tool-server client builds");
        let mcp_sweep = McpRestartSweep::new(
            Arc::new(mcp_client),
            Arc::new(McpToolDispatch::new(Arc::clone(&store.writer))),
            Arc::clone(&services.reads),
        );
        StartupRecovery::new(StartupRecoveryDeps {
            machine_id: MachineId::new("machine-1".to_owned()).expect("the test's machine id"),
            reads: services.reads,
            writer: Arc::clone(&store.writer),
            appender: Arc::clone(&store.appender),
            projection_rebuild: services.projection_rebuild,
            damaged_history: services.damaged_history,
            restart_settle: services.restart_settle,
            provider_sessions: Arc::clone(&self.provider_sessions),
            questions,
            status,
            damage: services.damage,
            database_path: store.database.path(),
            data_folder: self.data_folder.path().to_path_buf(),
            copier: Arc::new(DatabaseFileCopier::with_stand_in(
                pass_through_start(&harness_test_name(module_path!(), COPY_STAND_IN)),
                Spawner::new(Handle::current()).expect("the spawner starts"),
            )),
            stop_intent: services.stop_intent,
            mcp_sweep,
        })
    }

    /// The stop intent beside the fixture's database file, the one the pass and damaged history
    /// read.
    pub(crate) fn stop_intent(&self) -> StopIntentFile {
        StopIntentFile::new(&self.store.database.path())
    }

    /// Damaged history over the fixture's services, reading the fixture's recovery state.
    pub(crate) fn damaged_history(&self) -> Arc<DamagedHistory> {
        self.services(Arc::clone(&self.status)).damaged_history
    }

    fn services(&self, status: Arc<RecoveryStatusTracker>) -> RecoveryServices {
        let store = &self.store;
        let reads = Arc::new(DatabaseReadPool::new(
            store.database.path(),
            TEST_STATEMENT_CAPACITY,
        ));
        let reads_status = Arc::clone(&status);
        let session_events = Arc::new(SessionService::new(
            Arc::clone(&reads),
            Arc::new(move |session_id: &SessionId| {
                reads_status.read_damaged_from_sequence(session_id)
            }),
        ));
        let damage = Arc::new(DatabaseDamageWatch::new());
        let mut projections: Vec<Box<dyn SessionProjection>> =
            vec![Box::new(PinnedEvents), Box::new(SkippedRunVersions)];
        if self.is_directory_rebuilt {
            projections.push(Box::new(SessionDirectoryProjection {
                open_sessions: OpenSessions::new(&self.followers),
            }));
        }
        let projection_rebuild = Arc::new(ProjectionRebuildService::new(
            Arc::clone(&reads),
            Arc::clone(&store.writer),
            Arc::clone(&session_events),
            Arc::clone(&damage),
            projections,
        ));
        let (approvals, _run_holds) = test_approval_service(
            &store.database,
            Arc::clone(&store.event_log),
            Arc::clone(&store.appender),
            Arc::clone(&store.writer),
            Arc::downgrade(&self.engine),
        );
        let restart_settle = Arc::new(RestartSettle::new(RestartSettleDeps {
            reads: Arc::clone(&reads),
            appender: Arc::clone(&store.appender),
            run_engine: Arc::clone(&self.engine),
            approvals,
            plans: Arc::new(self.plans()),
            providers: Arc::clone(&self.providers),
            delivery: self.delivery.clone(),
        }));
        let stop_intent = Arc::new(StopIntentFile::new(&store.database.path()));
        let damaged_history = Arc::new(DamagedHistory::new(DamagedHistoryDeps {
            reads: Arc::clone(&reads),
            session_events,
            appender: Arc::clone(&store.appender),
            writer: Arc::clone(&store.writer),
            projection_rebuild: Arc::clone(&projection_rebuild),
            restart_settle: Arc::clone(&restart_settle),
            run_engine: Arc::clone(&self.engine),
            purge: Arc::clone(&self.purges) as Arc<dyn SessionDeletePurge>,
            status,
            stop_intent: Arc::clone(&stop_intent),
        }));
        RecoveryServices {
            reads,
            damage,
            projection_rebuild,
            restart_settle,
            damaged_history,
            stop_intent,
        }
    }

    /// The plans service over the store.
    pub(crate) fn plans(&self) -> PlansService {
        PlansService::new(
            Arc::new(self.store.publisher()),
            Arc::clone(&self.store.appender),
            Arc::clone(&self.store.reads),
        )
    }

    /// A new session with a session row and no events.
    pub(crate) fn new_session(&self) -> SessionId {
        let session_id = test_session_id();
        insert_session_row(
            &self.store.database.reader(),
            session_id.text().as_str(),
            None,
            None,
        );
        session_id
    }

    /// A session the last start left stale, holding `count` pinned events, its row at
    /// `broken_at` no event, and a running run.
    pub(crate) async fn stale_session(
        &self,
        count: usize,
        broken_at: Option<i64>,
    ) -> (SessionId, RunId) {
        let session_id = self.new_session();
        self.store
            .writer
            .append_events(
                (0..count).map(|_| session_event_row(&session_id)).collect(),
                Vec::new(),
            )
            .await
            .expect("the session's events are stored");
        self.store
            .writer
            .write(vec![mark_stale_statement(&session_id)])
            .await
            .expect("the session's cursor is stale");
        if let Some(sequence) = broken_at {
            self.store
                .database
                .reader()
                .execute(
                    "UPDATE session_events SET payload = '[]'
                      WHERE session_id = ?1 AND sequence = ?2",
                    params![session_id.text().as_str(), sequence],
                )
                .expect("the test breaks the stored row");
        }
        let run_id = test_run_id();
        insert_run(&self.store.database, session_id, run_id, "running");
        (session_id, run_id)
    }

    /// The payloads of every `event_type` event of `session_id`, in log order.
    pub(crate) fn payloads(
        &self,
        session_id: &SessionId,
        event_type: SessionEventType,
    ) -> Vec<Value> {
        self.store
            .database
            .reader()
            .prepare(
                "SELECT payload FROM session_events WHERE session_id = ?1 AND type = ?2
                  ORDER BY sequence",
            )
            .expect("the test reads the log")
            .query_map(
                params![session_id.text().as_str(), event_type.as_str()],
                |row| row.get::<_, String>(0),
            )
            .expect("the log reads")
            .map(|payload| {
                serde_json::from_str(&payload.expect("a payload reads")).expect("a payload is JSON")
            })
            .collect()
    }

    /// The newest sequence of `session_id`'s log, `None` when it holds none.
    pub(crate) fn head(&self, session_id: &SessionId) -> Option<i64> {
        self.store
            .database
            .reader()
            .query_row(
                "SELECT MAX(sequence) FROM session_events WHERE session_id = ?1",
                [session_id.text().as_str()],
                |row| row.get(0),
            )
            .expect("the head reads")
    }

    /// The state `table`'s row `id` holds.
    pub(crate) fn state(&self, table: &str, id: &str) -> String {
        self.store
            .database
            .reader()
            .query_row(
                &format!("SELECT state FROM {table} WHERE id = ?1"),
                [id],
                |row| row.get(0),
            )
            .expect("the row's state reads")
    }

    /// Records an intervention of `kind` on `run_id` in `state`, with its stored `record`.
    pub(crate) fn record_intervention(
        &self,
        run_id: RunId,
        kind: &str,
        state: &str,
        record: &str,
    ) -> String {
        let id = mint_uuid_v7().to_string();
        self.store
            .database
            .reader()
            .execute(
                &format!(
                    "INSERT INTO interventions (id, target_run_id, type, state, payload, device_id,
                       expected_run_version, client_idempotency_key, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 'phone', 1, ?1, {DATABASE_NOW_SQL})"
                ),
                params![id, run_id.text().as_str(), kind, state, record],
            )
            .expect("the test records the intervention");
        id
    }

    /// Records a pending ask of `run_id` in `session_id`.
    pub(crate) fn record_pending_ask(&self, session_id: SessionId, run_id: RunId) -> String {
        let id = mint_uuid_v7().to_string();
        self.store
            .database
            .reader()
            .execute(
                &format!(
                    "INSERT INTO approval_requests (id, session_id, run_id, requested_by, category,
                       scope, resource_descriptor, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'agent-1', 'toolExecution', 'npm test', ?4,
                       {DATABASE_NOW_SQL}, {DATABASE_NOW_SQL})"
                ),
                params![
                    id,
                    session_id.text().as_str(),
                    run_id.text().as_str(),
                    json!({
                        "subject": "npm test",
                        "standingAllowOffered": true,
                        "projectScopeOffered": true,
                        "editable": true,
                        "action": {"kind": "command", "command": "npm test"},
                    })
                    .to_string(),
                ],
            )
            .expect("the test records the ask");
        id
    }

    /// Records a question of `run_id` in `session_id`, its agent waiting, that waits for its run,
    /// asked under `request_id`, and answers its id.
    pub(crate) fn record_question_waiting_for_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
        request_id: &str,
    ) -> String {
        let id = mint_uuid_v7().to_string();
        self.store
            .database
            .reader()
            .execute(
                "INSERT INTO questions (id, session_id, run_id, provider_request_id,
                   is_agent_waiting, state)
                 VALUES (?1, ?2, ?3, ?4, 1, 'waitingForRun')",
                params![
                    id,
                    session_id.text().as_str(),
                    run_id.text().as_str(),
                    request_id
                ],
            )
            .expect("the test records the question");
        id
    }

    /// Records the lead and its queued run so recovery can find the conversation on this provider.
    pub(crate) async fn bind_resumable(
        &self,
        run_id: RunId,
        provider_index: usize,
    ) -> RuntimeBindingId {
        let provider = STAND_IN_PROVIDERS[provider_index].provider_id();
        {
            let connection = self.store.database.reader();
            let session_id = RunStateReader::new(&connection)
                .read_run(&run_id)
                .expect("the run reads")
                .expect("the test inserted the run")
                .session_id;
            let now = WireInstant::now();
            let bound = session_read_bound(|_| None, &session_id, None);
            let agent_id = match read_session_lead(&connection, &session_id, bound)
                .expect("the session's lead reads")
            {
                Some(lead) => lead.agent_id,
                None => {
                    let agent_id = new_agent_id();
                    let created = session_created(
                        session_id,
                        agent_id.text().as_str(),
                        &binding(provider.as_str(), "test-model"),
                    );
                    insert_test_event(&connection, session_id, json!(created), None, now.as_str());
                    project(&connection, session_id, &created);
                    agent_id
                }
            };
            insert_test_event(
                &connection,
                session_id,
                json!({
                    "type": "agent.run.queued",
                    "payload": {
                        "sessionId": session_id,
                        "runId": run_id,
                        "runVersion": 0,
                        "newState": "queued",
                        "agentId": agent_id,
                        "admittedProviderAccountId": test_provider_account_id(),
                    },
                }),
                None,
                now.as_str(),
            );
        }
        bind_resumable(&self.bindings, run_id, provider).await
    }

    /// Appends `event`, a session event's `type` and `payload` as JSON, through the engine.
    pub(crate) async fn append(&self, session_id: SessionId, event: Value) {
        let event: SessionEvent = serde_json::from_value(event).expect("the test's event reads");
        sidekicks_session::run::engine::test_fixture::append(&self.engine, session_id, &event)
            .await;
    }
}

/// Queues a message for `run_id` of `session_id` through `writer` and answers its id.
pub(crate) async fn queue_message(
    writer: &DatabaseWriter,
    session_id: SessionId,
    run_id: RunId,
) -> QueueItemId {
    let body = QueueItemBody::Message(words("Look again"));
    insert_item(writer, session_id, run_id, body).await
}

/// Writes one run of `session` per entry of `runs` into `database`, each in its state's stored
/// word.
pub(crate) fn insert_runs(database: &TestDatabase, session: SessionId, runs: &[(RunId, &str)]) {
    for &(run_id, run_state) in runs {
        insert_run(database, session, run_id, run_state);
    }
}

// The provider sessions over `store`'s database, resuming on `providers`, each resume's runs
// settled through recovery's finalize over `engine`, whose delivery opens a paused run's session
// through them, with an interventions service wired to `engine` handing a pending interrupt again,
// a person's or a limit's.
fn resuming_provider_sessions(
    store: &ArtifactTestStore,
    engine: &Arc<RunEngine>,
    providers: &Arc<ProviderRegistry>,
    status: &Arc<RecoveryStatusTracker>,
) -> (Arc<ProviderSessions>, QueueDelivery) {
    let resumed_runs = Arc::new(PortRegistration::new("resumed runs"));
    let provider_sessions = test_provider_sessions(
        store
            .database
            .path()
            .parent()
            .expect("the database has a folder"),
        Arc::clone(&store.reads),
        (&store.event_log, &store.writer),
        Arc::clone(providers),
        engine.test_execution_postures(),
        Arc::clone(&resumed_runs),
        Arc::new(OrphanedAnswersStandIn::<ApprovalRequestId>::default()),
    );
    let delivery = test_delivery(
        Arc::clone(&store.reads),
        Arc::clone(&store.event_log),
        Arc::clone(&store.writer),
        Arc::clone(providers),
        &provider_sessions,
    );
    resumed_runs
        .register(Arc::new(ResumedRunsFinalize::new(ResumedRunsFinalizeDeps {
            decisions: Arc::new(crate::divergence::RecoveryDecisions::new(
                Arc::clone(&store.reads),
                Arc::clone(engine),
                Arc::clone(&store.appender),
                Arc::clone(status),
                std::sync::Weak::new(),
                std::sync::Weak::new(),
            )),
            delivery: delivery.clone(),
            interventions: test_intervention_service(
                Arc::clone(&store.reads),
                engine,
                Arc::clone(providers),
            ),
        })) as Arc<dyn ResumedRunsIngress>)
        .expect("a new port holds no ingress yet");
    (provider_sessions, delivery)
}

// The services the pass and damaged history share.
struct RecoveryServices {
    reads: Arc<DatabaseReadPool>,
    damage: Arc<DatabaseDamageWatch>,
    projection_rebuild: Arc<ProjectionRebuildService>,
    restart_settle: Arc<RestartSettle>,
    damaged_history: Arc<DamagedHistory>,
    stop_intent: Arc<StopIntentFile>,
}

/// A resumed conversation matching every anchor the test recorded.
pub(crate) fn expect_agreement(
    driver: &mut sidekicks_provider::driver::contract::MockProviderDriver,
) {
    driver.expect_read_record_after().returning(|params| {
        Box::pin(async move {
            Ok(sidekicks_provider::driver::record_reading::RecordReading {
                agreed_anchor: params.anchors.last().cloned(),
                provider_steps: Vec::new(),
                missing_turn_openings: Vec::new(),
            })
        })
    });
    driver
        .expect_release_resumed_deliveries()
        .returning(|_, _| Box::pin(async { Ok(()) }));
}
