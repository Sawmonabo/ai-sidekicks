use std::sync::atomic::Ordering;

use rstest::rstest;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::RunLimit;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::log_service::test_fixture::open_log;

use crate::questions::schema::schema_parts;
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::live::CutGuard;
use crate::run::engine::test_fixture::{
    append, held_driver, insert_run, stored_run_state, test_engine,
};
use crate::run::engine::tests::{
    DRIVER_HOLD, SETTLE_WAIT, continue_request, events, hand_limit_interrupter, hold_cut,
    step_stop, stored_events, token_limit, turn, turn_started_at,
};
use crate::run::state_change::RunWriteCompanions;
mod overlapping_stops;

// Killed by a retried token stop writing its reached event again, which the once-per-run
// guard refuses so no interrupt goes, by a retry sending no interrupt, by a failed hand that
// left no row keeping its cut, which no restart reads, by the token limit's read dropped at the
// interrupt's hand, and by that read kept past the run's end.
#[tokio::test]
async fn a_token_stop_retried_after_a_failed_interrupt_sends_the_interrupt_alone() {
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

    let refused = engine.stop_at_token_limit(run_id, token_limit()).await;
    assert!(
        matches!(refused, Err(RunEngineError::LimitInterrupt { .. })),
        "the first stop answers {refused:?}"
    );
    assert!(lock(&engine.live).cut_turns.is_empty());
    engine
        .stop_at_token_limit(run_id, token_limit())
        .await
        .expect("the retried stop's interrupt is accepted");
    assert_eq!(interventions.calls.load(Ordering::SeqCst), 2);
    // The hand takes the reached mark, and the run's calls are still refused until it ends.
    assert!(engine.has_reached_token_limit(run_id));
    // The interventions service ends the run with the limit it accepted at version 1.
    let ended = engine
        .end_run_for_interrupt(
            run_id,
            1,
            Some(RunLimit::TokenLimit),
            Some(turn(1)),
            RunWriteCompanions::default(),
        )
        .await
        .expect("the run ends at its limit");

    assert!(ended);
    assert!(!engine.has_reached_token_limit(run_id));
    assert_eq!(
        stored_events(&database, &run_id),
        events(&[
            ("agent.turn.started", None, None),
            ("agent.run.tokenLimit.reached", None, None),
            ("agent.turn.interrupted", Some("tokenLimit"), Some("daemon")),
            ("agent.run.stopped", None, None),
        ])
    );
    assert_eq!(
        stored_run_state(&database, &run_id),
        ("stopped".to_owned(), 2)
    );
}

// Killed by the interrupt alone reading a run being continued as ended, which sends no
// interrupt and leaves the continued run past the session's spend limit, and by a failed hand that
// left no row keeping its cut.
#[tokio::test]
async fn a_spend_stop_retried_during_a_continue_interrupts_the_continued_run() {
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

    let refused = engine.stop_at_spend_limit(run_id).await;
    assert!(
        matches!(refused, Err(RunEngineError::LimitInterrupt { .. })),
        "the first stop answers {refused:?}"
    );
    assert!(lock(&engine.live).cut_turns.is_empty());
    let ended = engine
        .end_run_for_interrupt(run_id, 1, None, None, RunWriteCompanions::default())
        .await
        .expect("the person's interrupt ends the run");
    assert!(ended);
    let (start_driver, driver_has_started, release_driver) = held_driver();
    let request = continue_request(run_id, start_driver);
    let stop_during_continue = async {
        driver_has_started
            .await
            .expect("the driver's start is reached");
        let release = async {
            tokio::time::sleep(DRIVER_HOLD).await;
            release_driver
                .send(())
                .expect("the continue still waits in its driver");
        };
        tokio::join!(engine.stop_at_spend_limit(run_id), release).0
    };
    let (continued, stopped) = tokio::time::timeout(SETTLE_WAIT, async {
        tokio::join!(engine.continue_run(request), stop_during_continue)
    })
    .await
    .expect("the continue and the stop settle");

    continued.expect("the continue runs the run again");
    stopped.expect("the retried stop's interrupt is accepted");
    assert_eq!(interventions.calls.load(Ordering::SeqCst), 2);
}

// Killed by a turn cut twice keeping the later cut whatever its rank, which ends it `stepLimit`
// once the step stop follows the token stop (`token_then_step_provider_end_first`), and by the step
// limit's own end writing its own cause on a turn the token limit cut too
// (`step_then_token_run_end_first`).
#[rstest]
#[case::step_then_token_provider_end_first(false, true)]
#[case::step_then_token_run_end_first(false, false)]
#[case::token_then_step_provider_end_first(true, true)]
#[tokio::test]
async fn a_turn_two_limits_cut_ends_with_the_higher_ranked_limit(
    #[case] is_token_first: bool,
    #[case] is_provider_end_first: bool,
) {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let _interventions = hand_limit_interrupter(&engine, 0);
    append(
        &engine,
        session_id,
        &turn_started_at(session_id, run_id, 1, 1),
    )
    .await;
    let stop_at_token = || async {
        engine
            .stop_at_token_limit(run_id, token_limit())
            .await
            .expect("the token limit's interrupt is accepted");
    };
    if is_token_first {
        stop_at_token().await;
    }
    engine
        .stop_at_limit(run_id, step_stop(1))
        .await
        .expect("the step limit's interrupt is accepted");
    if !is_token_first {
        stop_at_token().await;
    }

    let origin = if is_provider_end_first {
        let turn_ended = engine
            .record_turn_end(
                run_id,
                ProviderTurnEnd {
                    turn_number: turn(1),
                    outcome: TurnOutcome::Interrupted(None),
                },
            )
            .await
            .expect("the provider's end of the cut turn is written");
        assert!(turn_ended.written);
        "provider"
    } else {
        let ended = engine
            .end_run_for_interrupt(
                run_id,
                1,
                Some(RunLimit::StepLimit),
                Some(turn(1)),
                RunWriteCompanions::default(),
            )
            .await
            .expect("the step limit's end ends the run");
        assert!(ended);
        "daemon"
    };

    let turn_end = stored_events(&database, &run_id)
        .into_iter()
        .find(|(event_type, _, _)| event_type == "agent.turn.interrupted");
    assert_eq!(
        turn_end,
        Some((
            "agent.turn.interrupted".to_owned(),
            Some("tokenLimit".to_owned()),
            Some(origin.to_owned())
        ))
    );
}

// A limit stop dropped before it decides, as when the daemon's stop cuts its hand, keeps the cut
// its written row names and withdraws a cut no row names, forgetting the row's mark either way.
// Killed by the drop withdrawing every cut (the written row's turn reads no cut), by the mark
// ignored or never set (the same), and by the mark left behind (the marks are not empty).
#[rstest]
#[case::its_row_written(true)]
#[case::no_row_written(false)]
#[tokio::test]
async fn a_dropped_limit_stop_keeps_only_a_cut_its_row_names(#[case] is_row_written: bool) {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, test_session_id(), run_id, "running");
    let engine = test_engine(&database, log.service, home.path());
    let cut = hold_cut(&engine, run_id, turn(1), RunLimit::TokenLimit);
    let guard = CutGuard {
        live: &engine.live,
        key: Some((run_id, turn(1))),
        stop_id: cut.stop_id,
    };
    if is_row_written {
        engine.keep_cut_named_by_row(run_id, cut);
    }

    drop(guard);

    assert_eq!(
        engine.held_cut_limit(run_id, turn(1)),
        is_row_written.then_some(RunLimit::TokenLimit)
    );
    assert!(lock(&engine.live).rowed_cuts.is_empty());
}
