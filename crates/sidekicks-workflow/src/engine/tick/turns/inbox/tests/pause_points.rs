//! An approval pause's snapshot point, taken before its card, and what a pausing run holds until
//! its point ends.

use std::time::{Duration, SystemTime};

use serde_json::json;
use sidekicks_contracts::git::local::WorkflowRunSnapshotPoint;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::run::snapshot::{WorkflowRunEpoch, WorkflowRunPauseNumber};

use super::{approval, stored_deadline, wall_instant};
use crate::engine::ports::WorkflowRunSnapshotPointRequest;
use crate::engine::tick::turns::tests::harness::ports::OrderedCall;
use crate::engine::tick::turns::tests::harness::{Harness, QUIET, edge, item, node, step_column};
/// The order log's line for pause `pause_number` of the first execution of the run of `harness`.
fn pause_point(harness: &Harness, pause_number: u64) -> OrderedCall {
    OrderedCall::Point(WorkflowRunSnapshotPointRequest {
        session_id: harness.scope.session_id,
        workflow_run_id: harness.scope.run_id,
        point: WorkflowRunSnapshotPoint::Pause {
            epoch: WorkflowRunEpoch(SafeInt::ZERO),
            pause_number: WorkflowRunPauseNumber(
                SafeInt::new(pause_number).expect("the test's pause number"),
            ),
        },
    })
}

/// The order log's line for the card raised for `wait_id`.
fn card(wait_id: UuidTextForm) -> OrderedCall {
    OrderedCall::Ask {
        kind: "approval",
        wait_id,
    }
}

/// A pausing run's answer and its deadline both wait for its point, and the turn the point's end
/// opens takes the answer first: an answer that came before its wait's deadline still wins.
/// Kills: the deadline's report not held (`P` reads `failed` in the window); held reports
/// replayed before held answers, so the deadline settles the wait and the answer is refused (the
/// answer's value and `P`'s status).
#[tokio::test]
async fn a_held_answer_wins_over_its_held_deadline() {
    let mut harness = Harness::new(None).await;
    harness.points.set_gate(false);
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("G", "test.gated", 1, None),
                node("P", "test.approve", 2, None),
            ],
            &[edge("trigger", "G", 0), edge("G", "P", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "G", "status").as_deref() == Some("running"))
        .await;
    harness.wait_for_earlier_turns().await;
    harness.signal.go.notify_one();
    assert_eq!(harness.ordered_calls(1).await, [pause_point(&harness, 1)]);
    harness.wait_for_earlier_turns().await;
    assert_eq!(
        harness.armed(),
        Some(wall_instant(&stored_deadline(&harness, "P")))
    );

    let p_wait = harness.wait_id("P");
    let (answer, gate) = approval(&harness, 1);
    let (answered, ()) = tokio::join!(harness.answer(p_wait, answer, gate), async {
        tokio::time::sleep(QUIET).await;
        harness
            .clock
            .set_now(SystemTime::now() + Duration::from_secs(61));
        tokio::time::sleep(QUIET).await;
        assert_eq!(harness.status("P").as_deref(), Some("waiting"));
        harness.points.set_gate(true);
    });

    assert_eq!(answered, Ok(Ok(())));
    assert_eq!(harness.status("P").as_deref(), Some("succeeded"));
}
