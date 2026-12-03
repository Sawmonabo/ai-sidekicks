//! The daemon's own interrupt of a run at a limit through the service, over the interventions'
//! test harness: its row, its bound and late outcome and its read before the dispatch.

pub(crate) mod owed_limit;
mod restart;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use rstest::rstest;
use rusqlite::{Connection, params};
use serde_json::Value;
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::intervention::{
    InterventionId, InterventionType, LimitInterruptRecord, RunLimit,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::unanswered;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_store::database::statement::DATABASE_NOW_SQL;
use tokio::sync::oneshot;

use crate::interventions::service::InterventionTarget;
use crate::interventions::service::tests::{Harness, applied, harness};
use crate::run::engine::test_fixture::stored_run_state;
use crate::run::engine::tests::{hold_cut, turn};
use crate::run::limit_interrupter::{LimitInterruptFailure, LimitInterrupter};
use crate::run::state_change::RunStateChange;

// Records an `accepted` interrupt of the harness's run at `limit`, naming the cut `turn_number`,
// accepted at version 1, as its write would, and answers its id.
fn record_accepted_row(
    harness: &Harness,
    limit: RunLimit,
    turn_number: Option<SafeInt<1>>,
) -> InterventionId {
    let record = serde_json::to_string(&LimitInterruptRecord { limit, turn_number })
        .expect("a limit's record serializes");
    let id = mint_uuid_v7().to_string();
    harness
        .database
        .reader()
        .execute(
            &format!(
                "INSERT INTO interventions (id, target_run_id, type, state, payload,
                   expected_run_version, client_idempotency_key, created_at)
                 VALUES (?1, ?2, 'interrupt', 'accepted', ?3, 1, ?1, {DATABASE_NOW_SQL})"
            ),
            params![id, harness.run_id.text().as_str(), record],
        )
        .expect("the test records the pending interrupt");
    InterventionId::new(&id).expect("a minted UUID is an intervention id")
}

// Hands the harness's engine its service, as the daemon's start does.
pub(crate) fn hand_service_to_engine(harness: &Harness) {
    let interrupter: Arc<dyn LimitInterrupter> = harness.service.clone();
    let interrupter: Weak<dyn LimitInterrupter> = Arc::downgrade(&interrupter);
    assert!(harness.engine.set_limit_interrupter(interrupter).is_ok());
}

/// What the driver does with the limit's interrupt.
#[derive(Clone, Copy, Debug)]
enum DriverAnswer {
    /// It cuts the turn.
    Applies,
    /// It throws.
    Throws,
    /// It throws after the row was moved back to `requested`, so the move to `failed` is
    /// refused.
    ThrowsWithRowMoved,
    /// It is never called: the run has ended.
    NeverCalled,
}

/// What the driver answers a hand past its bound.
#[derive(Clone, Copy, Debug)]
enum LateAnswer {
    /// It throws.
    Throws,
    /// It cuts the turn.
    Applies,
}

// A hand past its bound answers with its row pending and records its late outcome: a late
// failure withdraws the stop's own cut and owes the limit again, so the run's return from a wait
// hands it once more and that hand ends the run, and a late apply ends the run with the limit's
// cause itself. Killed by answering past the bound with no row, dropping the late record, not
// handing the late failure its cut, not re-arming, or a late apply that leaves the run running.
#[rstest]
#[case::late_failure(LateAnswer::Throws)]
#[case::late_apply(LateAnswer::Applies)]
#[tokio::test]
async fn a_hand_past_its_bound_answers_pending_and_records_its_late_outcome(
    #[case] late: LateAnswer,
) {
    let (release, released) = oneshot::channel::<()>();
    let released = Mutex::new(Some(released));
    let calls = AtomicUsize::new(0);
    let mut driver = MockProviderDriver::new();
    driver
        .expect_apply_intervention()
        .times(match late {
            LateAnswer::Throws => 2,
            LateAnswer::Applies => 1,
        })
        .returning(move |_| {
            let is_first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            let released = released.lock().expect("the release is not poisoned").take();
            async move {
                if !is_first {
                    return Ok(applied());
                }
                released
                    .expect("the first call takes the release")
                    .await
                    .expect("the test releases the driver");
                match late {
                    LateAnswer::Throws => {
                        Err(DriverError::Internal("the provider never answered".into()))
                    }
                    LateAnswer::Applies => Ok(applied()),
                }
            }
            .boxed()
        });
    let harness = harness(driver).await;
    hand_service_to_engine(&harness);
    // Only a late failure leaves the run live with a turn to cut; a late apply's end reads none.
    let turn = SafeInt::new(3).expect("3 is a turn number");
    let cut = match late {
        LateAnswer::Throws => Some(hold_cut(
            &harness.engine,
            harness.run_id,
            turn,
            RunLimit::TokenLimit,
        )),
        LateAnswer::Applies => None,
    };

    let handed = harness
        .service
        .interrupt_for_limit(harness.run_id, RunLimit::TokenLimit, cut)
        .await;
    assert!(
        matches!(handed, Err(LimitInterruptFailure::RowPending { .. })),
        "{handed:?}"
    );
    assert_eq!(harness.stored_rows()[0].0, "accepted");
    release.send(()).expect("the hand waits on the driver");
    // The hand holds the run's interrupt lock until its late outcome is recorded.
    drop(harness.service.interrupt_lock.acquire(harness.run_id).await);
    if let LateAnswer::Applies = late {
        assert_eq!(harness.stored_rows()[0].0, "applied");
        assert_eq!(
            stored_run_state(&harness.database, &harness.run_id).0,
            "stopped"
        );
        return;
    }
    assert_eq!(harness.stored_rows()[0].0, "failed");
    assert_eq!(harness.engine.held_cut_limit(harness.run_id, turn), None);

    harness.set_run("waitingForApproval", 2);
    let written = harness
        .engine
        .apply_provider_state_change(
            RunStateChange::new(
                harness.run_id,
                RunStateEntry::Running {
                    execution_posture: None,
                },
            ),
            None,
        )
        .await
        .expect("the run returns to running");

    assert!(
        written.resend_failure.is_none(),
        "{:?}",
        written.resend_failure
    );
    let rows = harness.stored_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].0, "applied");
    assert_eq!(
        stored_run_state(&harness.database, &harness.run_id).0,
        "stopped"
    );
}

// A step limit's hand the provider got with no answer back answers with its row pending, never
// failed, so the stop's cut stays; the provider's `interrupted` end then ends the cut turn with
// the step limit's cause and settles the row `applied` in the run's own end. Killed by recording
// the unanswered hand as failed, which leaves no row and withdraws the cut.
#[tokio::test]
async fn an_unanswered_step_hand_keeps_its_cut_until_the_providers_end() {
    let mut driver = MockProviderDriver::new();
    driver
        .expect_apply_intervention()
        .times(1)
        .returning(|_| async { Err(unanswered()) }.boxed());
    let harness = harness(driver).await;
    hand_service_to_engine(&harness);
    let turn = SafeInt::new(3).expect("3 is a turn number");
    let cut = hold_cut(&harness.engine, harness.run_id, turn, RunLimit::StepLimit);

    let handed = harness
        .service
        .interrupt_for_limit(harness.run_id, RunLimit::StepLimit, Some(cut))
        .await;
    let row_while_pending = harness.stored_rows()[0].0.clone();
    let cut_while_pending = harness.engine.held_cut_limit(harness.run_id, turn);
    let ended = harness
        .engine
        .apply_provider_state_change(
            RunStateChange::new(
                harness.run_id,
                RunStateEntry::Interrupted {
                    intended_close: None,
                    trigger: None,
                },
            ),
            Some(ProviderTurnEnd {
                turn_number: turn,
                outcome: TurnOutcome::Interrupted(None),
            }),
        )
        .await
        .expect("the provider's end is written");

    assert!(
        matches!(handed, Err(LimitInterruptFailure::RowPending { .. })),
        "{handed:?}"
    );
    assert!(ended.resend_failure.is_none(), "{:?}", ended.resend_failure);
    assert_eq!(row_while_pending, "accepted");
    assert_eq!(cut_while_pending, Some(RunLimit::StepLimit));
    assert_eq!(harness.stored_rows()[0].0, "applied");
    let cause: String = harness
        .database
        .reader()
        .query_row(
            "SELECT json_extract(payload, '$.cause') FROM session_events
             WHERE session_id = ?1 AND type = 'agent.turn.interrupted'",
            [harness.session_id.text().as_str()],
            |row| row.get(0),
        )
        .expect("the turn's end is stored");
    assert_eq!(cause, "stepLimit");
}
