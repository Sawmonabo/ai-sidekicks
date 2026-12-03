use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::questions::schema::schema_parts;
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::test_fixture::{append, insert_run, test_engine};
use crate::run::engine::tests::{
    arm_step_count, events, hand_limit_interrupter, provider_end, stored_events, turn,
    turn_started_at,
};
use crate::run::state_change::RunWriteCompanions;
use rstest::rstest;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::RunLimit;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::log_service::test_fixture::open_log;

mod checkpoints;

// Killed by the count marking its turn reached only once the reached event lands: two steps of
// one turn delivered at once then both write that turn's reached event.
#[tokio::test]
async fn two_steps_delivered_at_once_write_one_reached_event() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let interventions = hand_limit_interrupter(&engine, 0);
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 1, 1),
    )
    .await;
    arm_step_count(&engine, run_id, 1, 1);

    let (first, second) = tokio::join!(engine.count_step(run_id), engine.count_step(run_id));
    first.expect("the first step is counted");
    second.expect("the second step is counted");

    assert_eq!(interventions.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        stored_events(&database, &run_id),
        events(&[
            ("agent.turn.started", None, None),
            ("agent.run.stepLimit.reached", None, None),
        ])
    );
}

// Killed by a step stop deciding from the run's owed interrupt rather than its own turn's count:
// turn 2 reaching its own bound then writes no reached event of its own.
#[tokio::test]
async fn a_later_turn_reaching_its_bound_writes_its_own_reached_event_and_one_hand_clears_both() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let interventions = hand_limit_interrupter(&engine, 2);
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 1, 1),
    )
    .await;
    arm_step_count(&engine, run_id, 1, 1);
    let refused = engine.count_step(run_id).await;
    assert!(
        matches!(refused, Err(RunEngineError::LimitInterrupt { .. })),
        "the stop answers {refused:?}"
    );
    let turn_one_ended = engine
        .record_turn_end(run_id, provider_end(1))
        .await
        .expect("the provider's end of the cut turn is written");
    assert!(turn_one_ended.resend_failure.is_some());
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 2, 1),
    )
    .await;
    arm_step_count(&engine, run_id, 2, 1);

    engine
        .count_step(run_id)
        .await
        .expect("turn 2's stop hands the interrupt");

    assert_eq!(interventions.calls.load(Ordering::SeqCst), 3);
    assert!(lock(&engine.live).reached_limits.is_empty());
    assert_eq!(
        stored_events(&database, &run_id),
        events(&[
            ("agent.turn.started", None, None),
            ("agent.run.stepLimit.reached", None, None),
            ("agent.turn.interrupted", None, Some("provider")),
            ("agent.turn.started", None, None),
            ("agent.run.stepLimit.reached", None, None),
        ])
    );
}

// Killed by the step interrupt handed again at a turn's end going straight to the interventions
// service: the open turn it cuts then holds no cut, and ends with the limit only when the run's
// end lands before its provider's frame; and by the hand leaving that turn's count unmarked, so
// its own bound writes a second reached event and sends a second interrupt.
#[rstest]
#[case::run_end_first(true)]
#[case::provider_end_first(false)]
#[tokio::test]
async fn a_step_interrupt_handed_again_cuts_the_open_turn_whichever_end_lands_first(
    #[case] is_run_end_first: bool,
) {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let interventions = hand_limit_interrupter(&engine, 1);
    // Turn 1 reached its bound and its interrupt failed; turn 2 started before turn 1's end,
    // which hands the interrupt again.
    for turn_number in 1..=2 {
        append(
            &engine,
            session_id,
            &turn_started_at(session_id, run_id, turn_number, 1),
        )
        .await;
    }
    arm_step_count(&engine, run_id, 1, 1);
    let refused = engine.count_step(run_id).await;
    assert!(
        matches!(refused, Err(RunEngineError::LimitInterrupt { .. })),
        "the stop answers {refused:?}"
    );
    arm_step_count(&engine, run_id, 2, 1);
    let turn_one_ended = engine
        .record_turn_end(run_id, provider_end(1))
        .await
        .expect("the provider's end of the cut turn is written");
    assert!(turn_one_ended.resend_failure.is_none());
    assert_eq!(interventions.calls.load(Ordering::SeqCst), 2);
    // Turn 2, which the interrupt cut, reaching its own bound writes and sends nothing more.
    engine
        .count_step(run_id)
        .await
        .expect("turn 2's step is counted");
    assert_eq!(interventions.calls.load(Ordering::SeqCst), 2);

    // The interventions service ends the run with the limit it accepted at version 1.
    let end_run = || {
        engine.end_run_for_interrupt(
            run_id,
            1,
            Some(RunLimit::StepLimit),
            Some(turn(2)),
            RunWriteCompanions::default(),
        )
    };
    if is_run_end_first {
        assert!(end_run().await.expect("the run ends at its limit"));
    }
    let turn_two_ended = engine
        .record_turn_end(run_id, provider_end(2))
        .await
        .expect("the provider's end of turn 2 is read");
    assert_eq!(turn_two_ended.written, !is_run_end_first);
    if !is_run_end_first {
        assert!(end_run().await.expect("the run ends at its limit"));
    }

    let turn_two_cause: Option<String> = database
        .reader()
        .query_row(
            "SELECT json_extract(payload, '$.cause') FROM session_events
              WHERE run_id = ?1 AND type = 'agent.turn.interrupted' AND turn_number = 2",
            [run_id.text().as_str()],
            |row| row.get(0),
        )
        .expect("turn 2 holds one end");
    assert_eq!(turn_two_cause.as_deref(), Some("stepLimit"));
}

// Killed by a turn's reached write waiting on the step limit's interrupt another hand has in
// flight, which leaves turn 2 with no reached event of its own, and by the hand going while that
// one is in flight, which sends a second interrupt.
#[tokio::test]
async fn a_turn_reaching_its_bound_while_a_resend_is_in_flight_writes_its_reached_event_once() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let interventions = hand_limit_interrupter(&engine, 1);
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 1, 1),
    )
    .await;
    arm_step_count(&engine, run_id, 1, 1);
    let refused = engine.count_step(run_id).await;
    assert!(
        matches!(refused, Err(RunEngineError::LimitInterrupt { .. })),
        "the stop answers {refused:?}"
    );
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 2, 1),
    )
    .await;
    arm_step_count(&engine, run_id, 2, 1);
    // A resend of turn 1's interrupt is in flight.
    lock(&engine.live).step_interrupts_in_flight.insert(run_id);

    for _step in 1..=2 {
        engine
            .count_step(run_id)
            .await
            .expect("a step leaves the run to the hand in flight");
    }

    assert_eq!(interventions.calls.load(Ordering::SeqCst), 1);
    assert!(
        lock(&engine.live)
            .reached_limits
            .contains(&(run_id, RunLimit::StepLimit)),
        "the limit stays owed for the hand in flight"
    );
    assert_eq!(
        stored_events(&database, &run_id),
        events(&[
            ("agent.turn.started", None, None),
            ("agent.run.stepLimit.reached", None, None),
            ("agent.turn.started", None, None),
            ("agent.run.stepLimit.reached", None, None),
        ])
    );
}
