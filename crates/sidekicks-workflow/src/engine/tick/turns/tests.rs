use rstest::rstest;
use rusqlite::params;
use serde_json::{Map, Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::run::status::WorkflowStepStatus;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunMode;
use tokio::time::timeout;

use crate::engine::ports::AgentStepOutcome;
use crate::kinds::uncoded_step_error;
use crate::test_rows::{TestStep, assert_rebuild_rewrites_session_rows, insert_step};

pub(super) mod harness;
mod node_run;
mod restart;
mod stop_leftovers;
use harness::{Harness, QUIET, WAIT, edge, item, large_items, node, step_column};

/// A run whose last live step leaves it decides what still waits in that step's own write: a
/// step whose output is empty skips its successor, whose `workflow.step.skipped` carries the
/// row's sources, input, output and counts, and a cancel frees a join to run, which its
/// `workflow.step.canceled` readies. Mutations: a flush that waits for a later report; a step
/// the flush readies on no event.
#[rstest]
#[case::empty_output(false)]
#[case::cancel(true)]
#[tokio::test]
async fn a_quiet_run_flushes_in_the_same_turn(#[case] is_canceled: bool) {
    let mut harness = Harness::new(None).await;
    if !is_canceled {
        harness
            .start(
                vec![
                    node("trigger", "test.trigger", 0, None),
                    node("X", "test.empty", 1, None),
                    node("Y", "test.step", 2, None),
                ],
                &[edge("trigger", "X", 0), edge("X", "Y", 0)],
                vec![item(json!({}))],
                |_| {},
            )
            .await;
        harness
            .wait_until(|rows| step_column(rows, "Y", "status").is_some())
            .await;
        let (completed, _, occurred_at, _) = harness.event("workflow.step.completed", "X");
        let (skipped, _, _, payload) = harness.event("workflow.step.skipped", "Y");
        assert_eq!(
            (skipped, payload["reason"].clone()),
            (completed + 1, json!("noItems"))
        );
        assert_eq!(harness.status("Y").as_deref(), Some("skipped"));
        for (member, column) in [
            ("sources", "source_json"),
            ("inputRef", "input_ref"),
            ("outputRef", "output_ref"),
            ("outputItemCounts", "output_item_counts_json"),
        ] {
            let stored: Value = serde_json::from_str(
                &step_column(&harness.rows, "Y", column).expect("the skipped step's column"),
            )
            .expect("the column holds JSON");
            assert_eq!(payload[member], stored, "{member}");
        }
        assert_eq!(
            step_column(&harness.rows, "Y", "started_at"),
            Some(occurred_at)
        );
        return;
    }
    let cancel = harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("P", "test.step", 1, None),
                node("Q", "test.wait", 2, None),
                node("M", "test.pair", 3, None),
            ],
            &[
                edge("trigger", "P", 0),
                edge("trigger", "Q", 0),
                edge("P", "M", 0),
                edge("Q", "M", 1),
            ],
            vec![item(json!({}))],
            |_| {},
        )
        .await;
    harness
        .wait_until(|rows| step_column(rows, "P", "status").as_deref() == Some("succeeded"))
        .await;
    cancel.cancel();

    harness
        .wait_until(|rows| step_column(rows, "M", "status").is_some())
        .await;
    let (_, _, occurred_at, payload) = harness.event("workflow.step.canceled", "Q");
    assert_eq!(payload["readied"][0]["nodeId"], json!("M"));
    assert_eq!(
        step_column(&harness.rows, "M", "started_at"),
        Some(occurred_at)
    );
}

/// A turn whose write is refused, here at a row already holding its readied step's place, drops
/// its run. Mutations: the turn's artifact left behind; the run kept live; its steps left running.
#[tokio::test]
async fn a_failed_turn_drops_its_run_and_deletes_its_payloads() {
    let mut harness = Harness::new(None).await;
    let run_id = harness.scope.run_id.text().as_str().to_owned();
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("S", "test.wait", 1, None),
                node("X", "test.large", 2, None),
                node("A", "test.step", 3, None),
            ],
            &[
                edge("trigger", "S", 0),
                edge("trigger", "X", 0),
                edge("X", "A", 0),
            ],
            vec![item(json!({}))],
            |rows| {
                insert_step(
                    rows,
                    &run_id,
                    &TestStep {
                        execution_index: 3,
                        status: WorkflowStepStatus::Pending,
                        wait_cause: None,
                        wait_account_id: None,
                        resume_at: None,
                    },
                );
            },
        )
        .await;
    harness
        .wait_until(|rows| {
            ["S", "X"]
                .iter()
                .all(|node_id| step_column(rows, node_id, "status").as_deref() == Some("running"))
        })
        .await;
    harness.signal.release.notify_one();

    timeout(WAIT, harness.signal.reached.notified())
        .await
        .expect("the dropped run's cancel reaches its running step");
    tokio::time::sleep(QUIET).await;

    let written: Vec<_> = harness
        .payloads
        .writes()
        .into_iter()
        .map(|kept| kept.artifact_id)
        .collect();
    assert_eq!(written.len(), 2, "X's output and A's input are artifacts");
    assert_eq!(harness.payloads.deletes(), written);
    let failed = harness.record_lines("turnWriteFailed");
    assert_eq!(failed.len(), 1);
    let error = failed[0]["error"].as_str().expect("the error is text");
    assert!(error.contains("UNIQUE constraint failed"), "{error}");
    assert_eq!(harness.status("S").as_deref(), Some("running"));
    assert_eq!(harness.status("X").as_deref(), Some("running"));
    assert!(
        harness
            .events()
            .iter()
            .all(|(_, event_type, _, _)| event_type != "workflow.step.canceled"),
        "a later report of the dropped run writes nothing"
    );
}

/// A's output, its input passed on, is above the inline cap, and the store refuses every write
/// past A's input; with no error route the failure parks the run, and passed on, the input the
/// failure passes on cannot be stored either, which ends the run. Mutations: the failure swallowed
/// and the step left running; a re-report with no bound; a retry; a park or an end that writes no
/// run event.
#[rstest]
#[case::no_on_error(None, 1)]
#[case::continue_passes_on(Some("continue"), 2)]
#[tokio::test]
async fn a_step_whose_payload_cannot_be_stored_fails_in_its_place(
    #[case] on_error: Option<&str>,
    #[case] write_failures: usize,
) {
    let mut harness = Harness::new(Some(3)).await;
    harness
        .start(
            vec![
                node("trigger", "test.trigger", 0, None),
                node("A", "test.step", 1, on_error),
            ],
            &[edge("trigger", "A", 0)],
            large_items(),
            |_| {},
        )
        .await;

    harness
        .wait_until(|rows| step_column(rows, "A", "status").as_deref() == Some("failed"))
        .await;
    tokio::time::sleep(QUIET).await;

    let error: Value = serde_json::from_str(
        &step_column(&harness.rows, "A", "error_json").expect("the failed step's error"),
    )
    .expect("the error is JSON");
    assert_eq!(
        error["message"],
        json!("the step's payload could not be stored")
    );
    assert_eq!(
        step_column(&harness.rows, "A", "output_item_counts_json").as_deref(),
        Some("[]")
    );
    let output: Value = serde_json::from_str(
        &step_column(&harness.rows, "A", "output_ref").expect("the step's output"),
    )
    .expect("the output ref is JSON");
    assert_eq!(output, json!({ "kind": "inline", "items": [] }));
    let failed_events: Vec<String> = harness
        .events()
        .into_iter()
        .filter(|(_, _, _, payload)| payload["nodeId"] == json!("A"))
        .map(|(_, event_type, _, _)| event_type)
        .filter(|event_type| event_type.ends_with(".failed"))
        .collect();
    assert_eq!(
        failed_events,
        ["workflow.phase.failed", "workflow.step.failed"]
    );
    // With no error route the failure parks the run; passed on, the refused pass-on ends it.
    let run_failures: Vec<Value> = harness
        .events()
        .into_iter()
        .filter(|(_, event_type, _, _)| event_type == "workflow.run.failed")
        .map(|(_, _, _, payload)| payload["outcome"].clone())
        .collect();
    let outcome = if on_error.is_none() {
        "parked"
    } else {
        "ended"
    };
    assert_eq!(run_failures, [json!(outcome)]);
    assert_eq!(
        harness.record_lines("settlementWriteFailed").len(),
        write_failures
    );
    assert_eq!(harness.payloads.writes().len(), 3);
}
