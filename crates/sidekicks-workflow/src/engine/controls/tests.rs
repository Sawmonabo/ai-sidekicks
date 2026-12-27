//! The run controls over runs the tick does not hold, and the tick's refusals as the caller reads
//! them: each answer checked on the rows and events it leaves.

use std::sync::Arc;

use rusqlite::Connection;
use serde_json::Value;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::events::log_service::EVENT_LOG_STATEMENT_CAPACITY;
use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use tokio::sync::mpsc;

use super::{WorkflowRunControlError, WorkflowRunControls};
use crate::engine::event_record::EngineRecorder;
use crate::engine::ports::noticed_sessions::NoticedSessions;
use crate::engine::ports::withdrawn_cards::WithdrawnCards;
use crate::engine::ports::{KeptEngineRecords, RefusingPorts};
use crate::engine::tick::{EngineTickInput, RunCancelRefusal, RunResumeRefusal};
use crate::schema::schema_parts;
use crate::test_rows::{TEST_SESSION_ID, insert_chain_run, insert_workflow_version};

const DEFINITION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e60";
const VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e61";
const RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e62";
const LATER_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e63";
const ENDED_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e64";
const OTHER_CHAIN_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e65";
const STARTED: &str = "2026-10-02T00:00:00.000Z";
const ENDED: &str = "2026-10-02T00:05:00.000Z";

/// The controls over a test database holding one workflow version, a tick that answers every
/// cancel `cancel` and its one Resume `resume`, the binder they tell and the cards they withdraw.
struct ControlsTest {
    run_controls: WorkflowRunControls,
    rows: Connection,
    _database: TestDatabase,
}

/// `Stop them all` cancels every run of the chain still going, the first run included, each with
/// no reason, and passes over a run of the chain that ended and a run of another chain.
/// Mutations: read the runs by session rather than by chain; include the chain's ended run, whose
/// refusal fails the stop; give the cancels a reason.
#[tokio::test]
async fn stop_them_all_cancels_every_going_run_of_the_chain() {
    let test = ControlsTest::new(RunCancelRefusal::NotHeld, RunResumeRefusal::NotHeld).await;
    insert_chain_run(
        &test.rows,
        RUN_ID,
        VERSION_ID,
        TEST_SESSION_ID,
        STARTED,
        None,
    );
    insert_chain_run(
        &test.rows,
        LATER_RUN_ID,
        VERSION_ID,
        TEST_SESSION_ID,
        ENDED,
        Some(RUN_ID),
    );
    insert_chain_run(
        &test.rows,
        ENDED_RUN_ID,
        VERSION_ID,
        TEST_SESSION_ID,
        STARTED,
        Some(RUN_ID),
    );
    test.rows
        .execute(
            "UPDATE workflow_runs SET status = 'succeeded', finished_at = ?1 WHERE id = ?2",
            [ENDED, ENDED_RUN_ID],
        )
        .expect("the test ends a run of the chain");
    insert_chain_run(
        &test.rows,
        OTHER_CHAIN_RUN_ID,
        VERSION_ID,
        TEST_SESSION_ID,
        STARTED,
        None,
    );

    let stopped = test
        .run_controls
        .stop_chain(run_id(RUN_ID))
        .await
        .expect("the chain stops");

    let canceled: Vec<WorkflowRunId> = stopped
        .iter()
        .map(|response| response.workflow_run_id)
        .collect();
    assert_eq!(canceled, [run_id(RUN_ID), run_id(LATER_RUN_ID)]);
    let statuses: Vec<(String, String)> = test
        .rows
        .prepare("SELECT id, status FROM workflow_runs ORDER BY id")
        .expect("the test reads the runs")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("the test reads the runs")
        .collect::<rusqlite::Result<_>>()
        .expect("the runs read");
    let status_of = |id: &str| {
        statuses
            .iter()
            .find(|(stored, _)| stored == id)
            .map(|(_, status)| status.clone())
            .expect("the run is stored")
    };
    assert_eq!(status_of(RUN_ID), "canceled");
    assert_eq!(status_of(LATER_RUN_ID), "canceled");
    assert_eq!(status_of(ENDED_RUN_ID), "succeeded");
    assert_eq!(status_of(OTHER_CHAIN_RUN_ID), "waiting");

    let refusal = test
        .run_controls
        .resume(run_id(RUN_ID), None, None)
        .await
        .expect_err("the canceled run cannot resume");
    assert!(matches!(
        refusal,
        WorkflowRunControlError::Refused(error)
            if error.code == RefusalCode::WorkflowRunResumeNotParked
    ));
    assert!(
        events(&test.rows)
            .iter()
            .all(|(_, _, payload)| payload.get("reason").is_none()),
        "Stop them all gives no reason"
    );
}

impl ControlsTest {
    async fn new(cancel: RunCancelRefusal, resume: RunResumeRefusal) -> Self {
        let database = TestDatabase::new(schema_parts());
        let TestLog {
            service, writer, ..
        } = open_log(&database, None).await;
        let pool = Arc::new(DatabaseReadPool::new(
            database.path(),
            EVENT_LOG_STATEMENT_CAPACITY,
        ));
        let rows = database.reader();
        insert_workflow_version(&rows, DEFINITION_ID, VERSION_ID, "Nightly");
        let run_controls = WorkflowRunControls {
            inbox: refusing_tick(cancel, resume),
            pool,
            appender: SessionEventAppender::new(service, SESSION_EVENT_VERSION.clone()),
            release: crate::engine::release::RunRelease {
                binder: Arc::new(NoticedSessions::default()),
                writer,
                packages: crate::packages::test_packages(
                    database.path().with_extension("packages"),
                ),
            },
            cards: Arc::new(WithdrawnCards),
            recorder: Arc::new(EngineRecorder::new(Arc::new(KeptEngineRecords::default()))),
            snapshots: Arc::new(RefusingPorts),
            artifacts: Arc::new(crate::engine::ports::kept_payloads::KeptPayloads::default()),
        };
        Self {
            run_controls,
            rows,
            _database: database,
        }
    }
}

/// A tick's inbox that answers every cancel `cancel` and its one Resume `resume`.
fn refusing_tick(
    cancel: RunCancelRefusal,
    resume: RunResumeRefusal,
) -> mpsc::Sender<EngineTickInput> {
    let (inbox, mut inputs) = mpsc::channel(8);
    let mut resume = Some(resume);
    tokio::spawn(async move {
        while let Some(input) = inputs.recv().await {
            match input {
                EngineTickInput::Cancel(intake) => {
                    let _unheard = intake.reply.send(Err(cancel));
                }
                EngineTickInput::Resume(intake) => {
                    let refusal = resume.take().expect("the test resumes once");
                    let _unheard = intake.reply.send(Err(refusal));
                }
                EngineTickInput::Started(_)
                | EngineTickInput::Answer(_)
                | EngineTickInput::KeepGoing(_)
                | EngineTickInput::TakeBack(_)
                | EngineTickInput::RunLimitChanged => panic!("the controls send only controls"),
            }
        }
    });
    inbox
}

fn run_id(id: &str) -> WorkflowRunId {
    WorkflowRunId::new(id).expect("the test's run id")
}

/// Each event of the log, as its id, type and payload, in sequence order.
fn events(rows: &Connection) -> Vec<(String, String, Value)> {
    rows.prepare("SELECT id, type, payload FROM session_events ORDER BY sequence")
        .expect("the test reads the log")
        .query_map([], |row| {
            let payload: String = row.get(2)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                serde_json::from_str(&payload).expect("a payload is JSON"),
            ))
        })
        .expect("the test reads the log")
        .collect::<rusqlite::Result<_>>()
        .expect("the log reads")
}
