use rusqlite::params;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::events::{
    AgentInterventionRequestedPayload, AgentInterventionRequestedState, DaemonInterventionActor,
    InterventionActor,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{InterventionId, InterventionType};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::log_service::test_fixture::open_log;

use super::{
    LIMIT_INTERRUPT_ID, PERSON_INTERRUPT_ID, STEP_INTERRUPT_ID, limit_record, record_interrupt,
    running_at, step_limit_reached, token_limit_reached,
};
use crate::questions::schema::schema_parts;
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::settle::{RunSettled, SettleAttemptRead, SettleCaller};
use crate::run::engine::test_fixture::{
    append, insert_run, is_run_stopping, stored_run_state, test_engine,
};
use crate::run::engine::tests::{events, stored_events, turn_started_at};
use crate::run::read::{LiveRun, RunRead};
use crate::run::restart::{RestartFacts, decide_restart_settlement, read_restart_facts};
use crate::run::state_change::RunWriteError;

// Killed by the owed read joining the interventions, where the failed token interrupt and its
// requested event read as discharging the limit; by the person's pending interrupt or the
// newer step limit winning over the owed token limit; by applying only one pending interrupt,
// which leaves the other pending on an ended run; by ending only the newest open turn; by giving
// a row's limit to the newest turn rather than the one it names; and by reading a failed row as a
// cut, which ends turn 2 `tokenLimit`.
#[tokio::test]
async fn a_restart_stops_a_run_at_the_token_limit_its_log_still_owes() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    // Turn 1 was left open when turn 2 started; the token stop wrote its reached event on
    // turn 2 and its interrupt failed, a person's interrupt is still pending, a step stop of
    // turn 2 reached its bound and its interrupt is pending too, and turn 3 started before the
    // daemon went down.
    for turn_number in 1..=2 {
        append(
            &engine,
            session_id,
            &turn_started_at(session_id, run_id, turn_number, 1),
        )
        .await;
    }
    append(
        &engine,
        session_id,
        &token_limit_reached(session_id, run_id),
    )
    .await;
    let connection = database.reader();
    connection
        .execute(
            "INSERT INTO interventions (id, target_run_id, type, state, payload, device_id,
               expected_run_version, client_idempotency_key, created_at)
             VALUES (?1, ?2, 'interrupt', 'failed', ?5, NULL, 1, ?1,
                     '2026-01-01T00:00:00.000Z'),
                    (?3, ?2, 'interrupt', 'accepted', '{\"pending\":\"nextTurn\"}', 'phone',
                     1, ?3, '2026-01-01T00:00:01.000Z'),
                    (?4, ?2, 'interrupt', 'requested', ?6, NULL, 1, ?4,
                     '2026-01-01T00:00:02.000Z')",
            params![
                LIMIT_INTERRUPT_ID,
                run_id.text().as_str(),
                PERSON_INTERRUPT_ID,
                STEP_INTERRUPT_ID,
                limit_record("tokenLimit", 2),
                limit_record("stepLimit", 2),
            ],
        )
        .expect("the test records the run's interrupts");
    append(
        &engine,
        session_id,
        &SessionEvent::AgentInterventionRequested(AgentInterventionRequestedPayload {
            session_id,
            intervention_id: InterventionId::new(LIMIT_INTERRUPT_ID)
                .expect("the test's id is an intervention id"),
            target_run_id: run_id,
            intervention_type: InterventionType::Interrupt,
            state: AgentInterventionRequestedState::Value,
            actor: InterventionActor::Daemon(DaemonInterventionActor::Value),
        }),
    )
    .await;
    append(&engine, session_id, &step_limit_reached(session_id, run_id)).await;
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 3, 1),
    )
    .await;

    engine
        .settle_run_after_restart(
            &running_at(session_id, run_id, 1),
            is_run_stopping(&database, &run_id),
            "not resumed",
            None,
        )
        .await
        .expect("the restart settles the run");

    assert_eq!(
        stored_events(&database, &run_id),
        events(&[
            ("agent.turn.started", None, None),
            ("agent.turn.started", None, None),
            ("agent.run.tokenLimit.reached", None, None),
            ("agent.run.stepLimit.reached", None, None),
            ("agent.turn.started", None, None),
            (
                "agent.turn.interrupted",
                Some("daemonRestart"),
                Some("daemon")
            ),
            ("agent.turn.interrupted", Some("stepLimit"), Some("daemon")),
            (
                "agent.turn.interrupted",
                Some("daemonRestart"),
                Some("daemon")
            ),
            ("agent.run.stopped", None, None),
        ])
    );
    assert_eq!(
        stored_run_state(&database, &run_id),
        ("stopped".to_owned(), 2)
    );
    let interrupt_states: Vec<(String, String)> = connection
        .prepare("SELECT id, state FROM interventions ORDER BY id")
        .expect("the test reads the run's interrupts")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("the interrupts read")
        .collect::<Result<_, _>>()
        .expect("each interrupt reads");
    assert_eq!(
        interrupt_states,
        [
            (LIMIT_INTERRUPT_ID.to_owned(), "failed".to_owned()),
            (PERSON_INTERRUPT_ID.to_owned(), "applied".to_owned()),
            (STEP_INTERRUPT_ID.to_owned(), "applied".to_owned()),
        ],
        "every pending interrupt is applied by the run's end"
    );
}

// One record of a run's log before a restart.
#[derive(Clone, Copy, Debug)]
enum Logged {
    TurnStarted(u64),
    TurnCompleted(u64),
    StepReached,
    TokenReached,
    RunInterrupted,
    // The daemon's own interrupt row at a limit, naming the turn its stop cut, in a state.
    LimitRow(&'static str, u64, &'static str),
    // A faster-model retry still pending.
    RetryPending,
}

// Killed by the waiting-item guard's refusal read at any other position, which answers a run
// its queue still starts with an error, or by dropping the guard, which fails that run.
#[tokio::test]
async fn a_message_queued_while_a_restart_settles_a_queued_run_leaves_it_queued() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    let connection = database.reader();
    connection
        .execute(
            "INSERT INTO runs (run_id, session_id, state, run_version)
             VALUES (?1, ?2, 'queued', 0)",
            params![run_id.text().as_str(), session_id.text().as_str()],
        )
        .expect("the test queues the run");
    // Queued after the settle read the run had no message waiting.
    connection
        .execute(
            "INSERT INTO queue_items (id, session_id, state, target_run_id, position,
               created_at, updated_at)
             VALUES ('item', ?1, 'queued', ?2, 0, '', '')",
            params![session_id.text().as_str(), run_id.text().as_str()],
        )
        .expect("the test queues a message for the run");
    let engine = test_engine(&database, log.service, home.path());
    let run = LiveRun {
        run_id,
        run: RunRead {
            version: 0,
            session_id,
            state: RunState::Queued,
        },
        parent_run_id: None,
        reached_by: None,
    };

    let facts = RestartFacts {
        pending_interrupts: Vec::new(),
        owed_limit: None,
        turn_cuts: Vec::new(),
        is_stopping: false,
        has_queued_item: false,
        is_refusal_waiting: false,
    };
    let settled = engine
        .settle_run_from_facts(
            &run,
            &facts,
            decide_restart_settlement(&run, &facts),
            &SettleCaller::Restart {
                failure_detail: "the run could not be resumed",
            },
            SettleAttemptRead::default(),
            None,
        )
        .await
        .expect("a run its queue still starts is left");

    assert_eq!(
        settled,
        RunSettled {
            run: run.run,
            is_written: false
        }
    );
    assert_eq!(
        stored_run_state(&database, &run_id),
        ("queued".to_owned(), 0)
    );
    assert_eq!(stored_events(&database, &run_id), events(&[]));
}

// Killed by pushing the no-pending guard only when the settle read no pending interrupt, which
// lets the restart's end pass over an interrupt asked for after its read, and by pushing it
// before the moves, which refuses at another position.
#[tokio::test]
async fn a_restart_settle_is_refused_by_an_interrupt_asked_for_after_its_read() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let connection = database.reader();
    let record_interrupt = |id: &str, payload: &str, device_id: Option<&str>, created_at: &str| {
        connection
            .execute(
                "INSERT INTO interventions (id, target_run_id, type, state, payload, device_id,
                   expected_run_version, client_idempotency_key, created_at)
                 VALUES (?1, ?2, 'interrupt', 'accepted', ?3, ?4, 1, ?1, ?5)",
                params![id, run_id.text().as_str(), payload, device_id, created_at],
            )
            .expect("the test records the run's interrupt");
    };
    record_interrupt(
        PERSON_INTERRUPT_ID,
        r#"{"pending":"nextTurn"}"#,
        Some("phone"),
        "2026-01-01T00:00:00.000Z",
    );
    let run = running_at(session_id, run_id, 1);
    let facts = read_restart_facts(&connection, &run, is_run_stopping(&database, &run_id))
        .expect("the restart reads the run's facts");
    // The step limit's interrupt is asked for after the read.
    record_interrupt(
        STEP_INTERRUPT_ID,
        r#"{"limit":"stepLimit"}"#,
        None,
        "2026-01-01T00:00:01.000Z",
    );

    let settled = engine
        .settle_run_from_facts(
            &run,
            &facts,
            decide_restart_settlement(&run, &facts),
            &SettleCaller::Restart {
                failure_detail: "not resumed",
            },
            SettleAttemptRead::default(),
            None,
        )
        .await;

    let rows_read = facts.pending_interrupts.len();
    assert_eq!(rows_read, 1);
    assert!(
        matches!(
            settled,
            Err(RunEngineError::Change(RunWriteError::CompanionRefused {
                companion_index,
                ..
            })) if companion_index == rows_read
        ),
        "the settle answers {settled:?}"
    );
    assert_eq!(
        stored_run_state(&database, &run_id),
        ("running".to_owned(), 1)
    );
    assert_eq!(stored_events(&database, &run_id), events(&[]));
}
