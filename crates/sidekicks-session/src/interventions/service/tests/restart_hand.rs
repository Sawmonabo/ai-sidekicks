//! The interrupts a restart found pending, a person's and a limit's, handed again over the
//! harness's running run, an undo's handed nothing, and the daemon's stop of the engine's interrupt
//! hands that carry them and a limit's interrupt out.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use rstest::rstest;
use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::run::intervention::RunLimit;
use sidekicks_contracts::session::cost::TokensPerRun;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_store::database::statement::DATABASE_NOW_SQL;
use tokio::sync::oneshot;

use super::{Harness, applied, harness};
use crate::interventions::limit_stop::HandCanceled;
use crate::interventions::limit_stop::tests::hand_service_to_engine;
use crate::run::engine::errors::RunEngineError;
use crate::run::engine::test_fixture::stored_run_state;
use crate::run::engine::tests::SETTLE_WAIT;
use crate::run::limit_interrupter::{LimitInterruptFailure, LimitInterrupter};

/// How long the daemon's stop may take to cut an interrupt hand held in its driver.
const HAND_CUT_BOUND: Duration = Duration::from_secs(1);

/// A person's interrupt pending at the restart, as its stored record reads.
const PENDING_PERSON_RECORD: &str = r#"{"pending":"nextTurn"}"#;

// A limit's `accepted` row a restart found, whose hand ended with the old process, is carried out
// once as its live hand would: one driver call, the row `applied` and the run ended `interrupted`
// with the step limit's trigger, with no queue hold taken. Killed by the limit's arm dropped (the
// driver is never called and the run stays running) and by the row sent through the person's
// path (a hold taken and no trigger).
#[tokio::test]
async fn a_limits_accepted_row_left_by_a_restart_is_carried_out_once() {
    let mut driver = MockProviderDriver::new();
    driver
        .expect_apply_intervention()
        .times(1)
        .returning(|_| async { Ok(applied()) }.boxed());
    let harness = harness(driver).await;
    let limit = harness.record_pending_interrupt("accepted", r#"{"limit":"stepLimit"}"#, None);

    harness
        .service
        .carry_out_pending_interrupts(
            harness.session_id,
            harness.run_id,
            harness
                .service
                .read_pending(harness.run_id)
                .await
                .expect("pending limit"),
        )
        .await
        .expect("the limit's interrupt is carried out");

    assert_eq!(harness.intervention_state(&limit), "applied");
    assert_eq!(
        stored_run_state(&harness.database, &harness.run_id).0,
        "interrupted"
    );
    assert_eq!(harness.interrupted_trigger().as_deref(), Some("stepLimit"));
    assert_eq!(harness.holds_taken.load(Ordering::SeqCst), 0);
}

// An undo's `accepted` row a former process left, on a run whose provider kept its turn, is handed
// nothing: no driver call, no queue hold, the row still `accepted` for the turn's end and the run
// still running. Killed by the pending read keeping an undo's row while the restart hands it as a
// limit's or a person's (the driver is called, which the mock refuses).
#[tokio::test]
async fn a_restart_hands_an_undos_interrupt_nothing() {
    let mut driver = MockProviderDriver::new();
    driver.expect_apply_intervention().never();
    let harness = harness(driver).await;
    let undo = harness.record_pending_interrupt(
        "accepted",
        r#"{"undoKey":"0190f2a0-0000-7000-8000-000000000005"}"#,
        None,
    );

    harness
        .service
        .carry_out_pending_interrupts(
            harness.session_id,
            harness.run_id,
            harness
                .service
                .read_pending(harness.run_id)
                .await
                .expect("pending interrupts"),
        )
        .await
        .expect("the undo's row is left as it is");

    assert_eq!(harness.intervention_state(&undo), "accepted");
    assert_eq!(
        stored_run_state(&harness.database, &harness.run_id).0,
        "running"
    );
    assert_eq!(harness.holds_taken.load(Ordering::SeqCst), 0);
}

/// The engine's interrupt hand a test holds in its driver when the daemon's stop comes.
#[derive(Clone, Copy, Debug)]
enum HeldHand {
    /// The restart's hand of a person's interrupt pending at the restart.
    PendingAtRestart,
    /// The engine's stop of a run at its token limit.
    LimitStop,
    /// The interventions service's hand of a limit's interrupt.
    LimitHand,
}

// The daemon's stop cuts an interrupt hand held in its driver within a second, whichever hand it
// is: the restart's, the engine's limit stop, which then answers that no interventions service
// interrupts the run, and the service's limit hand, which answers its row pending as a hand the
// stop cut, well within its own bound. Killed by a bare spawn kept in any of the three (the
// stop's wait returns with the hand still held, or the caller's answer waits on the hand's own
// bound), by the token not selected (the stop's wait never returns), and by a cut read as a hand
// run to its end (the service's limit hand answers a hand past its bound).
#[rstest]
#[case::the_restarts_hand(HeldHand::PendingAtRestart)]
#[case::the_engines_limit_stop(HeldHand::LimitStop)]
#[case::the_services_limit_hand(HeldHand::LimitHand)]
#[tokio::test]
async fn the_stop_cuts_an_interrupt_hand_held_in_its_driver(#[case] hand: HeldHand) {
    let (driver, reaching) = driver_holding_its_interrupt();
    let harness = harness(driver).await;
    hand_service_to_engine(&harness);
    let (engine, service, run_id) = (
        Arc::clone(&harness.engine),
        Arc::clone(&harness.service),
        harness.run_id,
    );
    // Whether the caller's answer reads as the stop cut it, for a hand a caller waits on.
    let answer = match hand {
        HeldHand::PendingAtRestart => {
            harness.record_pending_interrupt("accepted", PENDING_PERSON_RECORD, Some("device-1"));
            service
                .hand_pending_interrupts_again(harness.session_id, run_id)
                .await
                .expect("the restart restores the interrupt hold");
            None
        }
        HeldHand::LimitStop => Some(tokio::spawn(async move {
            let token_limit =
                TokensPerRun(SafeInt::new(500_000).expect("the test's limit is a safe integer"));
            matches!(
                engine.stop_at_token_limit(run_id, token_limit).await,
                Err(RunEngineError::LimitInterrupterGone { .. })
            )
        })),
        HeldHand::LimitHand => Some(tokio::spawn(async move {
            matches!(
                service
                    .interrupt_for_limit(run_id, RunLimit::TokenLimit, None)
                    .await,
                Err(LimitInterruptFailure::RowPending { source })
                    if source.downcast_ref::<HandCanceled>().is_some()
            )
        })),
    };
    tokio::time::timeout(SETTLE_WAIT, reaching)
        .await
        .expect("the hand reaches the driver")
        .expect("the driver signals its call");

    tokio::time::timeout(HAND_CUT_BOUND, harness.engine.stop_interrupt_hands())
        .await
        .expect("the stop cuts the held hand within a second");

    if let Some(answer) = answer {
        let is_cut = tokio::time::timeout(HAND_CUT_BOUND, answer)
            .await
            .expect("the caller answers once the hand is cut")
            .expect("the caller's task ends");
        assert!(is_cut, "the caller's answer reads as the stop cut it");
    }
}

// A driver whose interrupt never answers, the call sent to the receiver once made.
fn driver_holding_its_interrupt() -> (MockProviderDriver, oneshot::Receiver<()>) {
    let (reached, reaching) = oneshot::channel();
    let reached = Mutex::new(Some(reached));
    let mut driver = MockProviderDriver::new();
    driver
        .expect_apply_intervention()
        .times(1)
        .returning(move |_| {
            if let Some(reached) = reached.lock().expect("the signal is not poisoned").take() {
                reached.send(()).expect("the test waits for the call");
            }
            std::future::pending().boxed()
        });
    (driver, reaching)
}

impl Harness {
    // Records an interrupt of the run left in `state` with its stored `record`, asked at version 1
    // from `device`, none for the daemon's own, as a restart finds it; answers its id.
    fn record_pending_interrupt(&self, state: &str, record: &str, device: Option<&str>) -> String {
        let id = mint_uuid_v7().to_string();
        self.database
            .reader()
            .execute(
                &format!(
                    "INSERT INTO interventions (id, target_run_id, type, state, payload, device_id,
                       expected_run_version, client_idempotency_key, created_at)
                     VALUES (?1, ?2, 'interrupt', ?3, ?4, ?5, 1, ?1, {DATABASE_NOW_SQL})"
                ),
                params![id, self.run_id.text().as_str(), state, record, device],
            )
            .expect("the test records the interrupt");
        id
    }

    // The state of intervention `id`.
    fn intervention_state(&self, id: &str) -> String {
        self.database
            .reader()
            .query_row(
                "SELECT state FROM interventions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .expect("the intervention's state reads")
    }

    // The trigger of the run's interrupted end, `None` when it carries none.
    fn interrupted_trigger(&self) -> Option<String> {
        self.database
            .reader()
            .query_row(
                "SELECT json_extract(payload, '$.trigger') FROM session_events
                  WHERE run_id = ?1 AND type = 'agent.run.interrupted'",
                [self.run_id.text().as_str()],
                |row| row.get(0),
            )
            .optional()
            .expect("the run's end reads")
            .expect("the run ended interrupted")
    }
}
