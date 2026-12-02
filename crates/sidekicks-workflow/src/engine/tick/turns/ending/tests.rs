//! The tick's run endings: every step settling, `flow.stopError`, the run cap and a person's
//! cancel, each checked on its rows and events, and the card of an approval wait a cancel ends.

use std::collections::BTreeMap;

use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};

use sidekicks_contracts::approval::ApprovalDecision;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::run::gate_resolution::WorkflowGateKind;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use tokio::time::timeout;

use crate::engine::tick::turns::ending::RunCancelRefusal;
use crate::engine::tick::turns::tests::harness::ports::WithdrawnCard;
use crate::engine::tick::turns::tests::harness::{
    Harness, QUIET, WAIT, edge, item, node, step_column,
};
use crate::engine::tick::{StepReport, StepReportKind, StepSettlement};
use crate::engine::waits::PersonWaitAnswer;
use crate::runs::gate_resolution::tests::gate_answer;
/// The key of the step of `node_id`, read from its row.
fn step_key(harness: &Harness, node_id: &str) -> WorkflowStepKey {
    let (attempt, execution_index): (i64, i64) = harness
        .rows
        .query_row(
            "SELECT attempt, execution_index FROM workflow_steps WHERE node_id = ?1",
            [node_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the step's row reads");
    serde_json::from_value(json!({
        "workflowRunId": harness.scope.run_id, "nodeId": node_id,
        "attempt": attempt, "executionIndex": execution_index,
    }))
    .expect("the step's key reads")
}

/// `kind` reported on the step of `node_id` now, as its driver or the deadline clock would.
async fn report(harness: &Harness, node_id: &str, kind: StepReportKind) {
    let report = StepReport {
        step: step_key(harness, node_id),
        at: WireInstant::now(),
        kind,
    };
    harness
        .reports
        .send(report)
        .await
        .unwrap_or_else(|_| panic!("the loop takes the report"));
}

/// The run cap of 60 s passing, reported on the step of `node_id` as the deadline clock would.
async fn report_run_cap(harness: &Harness, node_id: &str) {
    let limit_ms = SafeInt::new(60_000).expect("a cap");
    report(harness, node_id, StepReportKind::RunCapped { limit_ms }).await;
}

/// The step's completion passing its one item on, as its driver would report it.
fn completed() -> StepReportKind {
    StepReportKind::Settled(StepSettlement::Completed {
        outputs: vec![vec![item(json!({}))]],
        cost: None,
        log_lines: Vec::new(),
        run_variables: BTreeMap::new(),
    })
}

/// The id of the stored event of `event_type`.
fn event_id(harness: &Harness, event_type: &str) -> String {
    harness
        .rows
        .query_row(
            "SELECT id FROM session_events WHERE type = ?1",
            [event_type],
            |row| row.get(0),
        )
        .expect("the event is stored")
}

/// The stored error of the step of `node_id`, as JSON.
fn step_error(harness: &Harness, node_id: &str) -> Value {
    let error_json =
        step_column(&harness.rows, node_id, "error_json").expect("the step keeps its error");
    serde_json::from_str(&error_json).expect("a stored error is JSON")
}

/// The run's status, end and error as its row stores them.
fn run_row(rows: &Connection) -> (String, Option<String>, Option<String>) {
    rows.query_row(
        "SELECT status, finished_at, error_json FROM workflow_runs",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("the run's row reads")
}

/// Each run event of the log, as its type and payload, in sequence order.
fn run_events(harness: &Harness) -> Vec<(String, Value)> {
    harness
        .events()
        .into_iter()
        .filter(|(_, event_type, _, _)| {
            event_type.starts_with("workflow.run.") || event_type == "workflow.results.posted"
        })
        .map(|(_, event_type, _, payload)| (event_type, payload))
        .collect()
}

/// `flow.stopError` ends the run `failed` with its error and `outcome: ended`, in the write
/// that cancels its sibling waiting on a reply, whose wait columns empty, and the run leaves
/// the live set though its failed step is still live. Mutations: leave the waiting sibling
/// waiting; end the run only once no step is live, which never happens after a failure.
#[tokio::test]
async fn a_stop_error_ends_the_run_failed_and_cancels_its_waiting_sibling() {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("W", "test.ask", 1, None),
                node("S", "test.gatedStop", 2, None),
            ],
            &[edge("trigger", "W", 0), edge("trigger", "S", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "W", "status").as_deref() == Some("waiting"))
        .await;
    harness.signal.go.notify_one();
    harness.wait_until(|rows| run_row(rows).0 == "failed").await;
    tokio::time::sleep(QUIET).await;

    let (stored_status, finished_at, error_json) = run_row(&harness.rows);
    assert_eq!(stored_status, "failed");
    assert!(finished_at.is_some(), "the ended run has its end");
    let (_, _, _, step_failed) = harness.event("workflow.step.failed", "S");
    let run_error: Value =
        serde_json::from_str(&error_json.expect("the run keeps its error")).expect("JSON");
    assert_eq!(run_error, step_failed["error"]);
    assert_eq!(harness.status("W").as_deref(), Some("canceled"));
    for column in [
        "wait_cause",
        "wait_id",
        "wait_started_at",
        "wait_deadline_at",
    ] {
        assert_eq!(step_column(&harness.rows, "W", column), None, "{column}");
    }
    let (canceled, ..) = harness.event("workflow.step.canceled", "W");
    let (failed, ..) = harness.event("workflow.step.failed", "S");
    assert!(canceled > failed, "S's failure write cancels W");
    let ended: Vec<Value> = run_events(&harness)
        .into_iter()
        .filter(|(event_type, _)| event_type == "workflow.run.failed")
        .map(|(_, payload)| payload["outcome"].clone())
        .collect();
    assert_eq!(ended, [json!("ended")]);
    assert!(
        !harness.recorder.has_sequence(harness.scope.run_id),
        "the ended run leaves the live set"
    );
}

/// The run cap reported on B fails A, the run's earliest running step, `timedOut` `runCap`
/// whatever its `onError`, winds B down in one wave on A, and the run ends `failed` with A's
/// error only once A's own cancel settles. Mutations: cap the step the report names; route the
/// cap by `onError`, which passes A's input on; end the run before A settles.
#[tokio::test]
async fn the_run_cap_fails_the_earliest_running_step_and_ends_once_it_settles() {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("A", "test.linger", 1, Some("continue")),
                node("B", "test.wait", 2, None),
            ],
            &[edge("trigger", "A", 0), edge("trigger", "B", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    timeout(WAIT, harness.signal.running.notified())
        .await
        .expect("A runs");
    harness
        .wait_until(|rows| step_column(rows, "B", "status").as_deref() == Some("running"))
        .await;
    report_run_cap(&harness, "B").await;
    harness
        .wait_until(|rows| step_column(rows, "B", "status").as_deref() == Some("canceled"))
        .await;
    tokio::time::sleep(QUIET).await;

    assert_eq!(harness.status("A").as_deref(), Some("failed"));
    let capped = step_error(&harness, "A");
    assert_eq!(
        (&capped["code"], &capped["details"]["cause"]),
        (&json!("workflow.step.timedOut"), &json!("runCap"))
    );
    assert_eq!(
        run_row(&harness.rows),
        ("running".to_owned(), None, None),
        "the ending waits for A's own cancel"
    );
    let (wave, ..) = harness.event("workflow.parallelJoin.branchesCanceled", "A");
    let (_, _, _, sibling) = harness.event("workflow.phase.failed", "B");
    let (canceled, ..) = harness.event("workflow.step.canceled", "B");
    assert_eq!(sibling["cancellationReason"], json!("siblingFailure"));
    assert!(canceled > wave);

    harness.signal.release.notify_one();
    harness.wait_until(|rows| run_row(rows).0 == "failed").await;

    let (_, finished_at, error_json) = run_row(&harness.rows);
    assert!(finished_at.is_some());
    let run_error: Value =
        serde_json::from_str(&error_json.expect("the run keeps its error")).expect("JSON");
    assert_eq!(run_error, capped);
    let waves = harness
        .events()
        .into_iter()
        .filter(|(_, event_type, _, _)| event_type == "workflow.parallelJoin.branchesCanceled")
        .count();
    assert_eq!(waves, 1);
}

/// A cancel taken in the turn whose report settles the run's last step is refused as for an
/// ended run, and the run ends `succeeded`. Mutations: write `canceled` for a run whose steps
/// all succeeded.
#[tokio::test]
async fn a_cancel_in_the_turn_the_last_step_settles_leaves_the_run_succeeded() {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("A", "test.wait", 1, None),
            ],
            &[edge("trigger", "A", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "A", "status").as_deref() == Some("running"))
        .await;
    // Both sent with no await between them, so one turn takes the completion and the cancel.
    report(&harness, "A", completed()).await;
    let replied = harness.cancel("Too late").await;
    harness.wait_until(|rows| run_row(rows).1.is_some()).await;

    let answer = timeout(WAIT, replied)
        .await
        .expect("the loop replies in time")
        .expect("the loop keeps the reply");
    assert_eq!(answer, Err(RunCancelRefusal::Ending));
    assert_eq!(run_row(&harness.rows).0, "succeeded");
}

/// How the test's approval wait ends.
#[derive(Clone, Copy, Debug)]
enum ApprovalWaitEnding {
    /// A person's cancel of its run.
    Canceled,
    /// An approval of its card.
    Answered,
}

/// A cancel of a run waiting on an approval withdraws the wait's card once, after the write that
/// ends the wait commits, its intent and outcome recorded; an answered approval withdraws none.
/// Kills: the withdraw not queued in `report_settlement`; the withdraw made before the write; an
/// answer's settlement queuing one.
#[rstest]
#[case::canceled(ApprovalWaitEnding::Canceled)]
#[case::answered(ApprovalWaitEnding::Answered)]
#[tokio::test]
async fn an_approval_wait_ended_unanswered_withdraws_its_card_after_its_write(
    #[case] ending: ApprovalWaitEnding,
) {
    let mut harness = Harness::new(None).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("approve", "test.approve", 1, None),
            ],
            &[edge("trigger", "approve", 0)],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "approve", "status").as_deref() == Some("waiting"))
        .await;
    harness.wait_for_earlier_turns().await;
    let wait_id = harness.wait_id("approve");

    let expected = match ending {
        ApprovalWaitEnding::Canceled => {
            let replied = harness.cancel("Not needed any more").await;
            timeout(WAIT, replied)
                .await
                .expect("the loop replies in time")
                .expect("the loop keeps the reply")
                .expect("the cancel is taken");
            vec![WithdrawnCard {
                wait_id,
                is_wait_stored: false,
            }]
        }
        ApprovalWaitEnding::Answered => {
            let run_id = harness.scope.run_id.text().as_str().to_owned();
            let decision = ApprovalDecision::Approved;
            let gate = gate_answer(&run_id, 1, WorkflowGateKind::HumanApproval, decision);
            let answer = PersonWaitAnswer::Approval(decision);
            assert_eq!(
                harness.answer(wait_id, answer, Some(gate)).await,
                Ok(Ok(()))
            );
            Vec::new()
        }
    };
    harness.wait_for_earlier_turns().await;

    assert_eq!(harness.asks.withdrawn(), expected);
    let intents = harness.record_lines("withdrawingCard");
    assert_eq!(intents.len(), expected.len());
    for intent in &intents {
        assert_eq!(intent["waitId"], json!(wait_id));
        let outcomes: Vec<Value> = harness
            .records
            .lines()
            .into_iter()
            .filter(|line| {
                line["phase"] == json!("outcome") && line["intentSequence"] == intent["sequence"]
            })
            .map(|line| line["record"].clone())
            .collect();
        assert_eq!(outcomes, [json!("done")]);
    }
}
