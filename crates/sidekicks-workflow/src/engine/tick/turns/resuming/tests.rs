//! A person's Resume in the tick: refused, writing nothing, on a run with nothing a Resume lifts;
//! on a failed park, the failed step and each step the park canceled run again as new attempts
//! while every other wait stays; and a Resume moving a failed park to another version, its
//! unchanged steps kept and the rest run there.

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sidekicks_contracts::workflow::definition::document::{
    WorkflowEdge, WorkflowNode, WorkflowVersionId,
};
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{RunResumeIntake, RunResumeRefusal};
use crate::engine::tick::turns::EngineTickInput;
use crate::engine::tick::turns::tests::harness::{
    Harness, WAIT, attempt_column, edge, item, node, run_status, step_column,
};
use crate::test_rows::{insert_later_workflow_version, insert_workflow_version_body};

/// The version a re-pin moves the scope's run to.
const TARGET_VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e70";

/// A Resume moving a run parked on F's failure, after `A` and `B` succeeded, to a version that
/// changes B's params keeps A's step as it stands, writing it no new row, and runs B and F again
/// on the target, B fresh on A's kept step and F as its next attempt. Kills: B's step kept though
/// B changed; A run or written again though it did not change; B fed by anything but A's kept
/// step; F, after B, never run.
#[tokio::test]
async fn a_repin_reuses_the_unchanged_steps_and_runs_a_changed_node_and_what_follows() {
    let mut harness = Harness::new(None).await;
    let nodes = vec![
        node("trigger", "test.trigger", 0, None),
        node("A", "test.step", 1, None),
        node("B", "test.step", 2, None),
        node("F", "test.gatedFailure", 3, None),
    ];
    let edges = [
        edge("trigger", "A", 0),
        edge("A", "B", 0),
        edge("B", "F", 0),
    ];
    let mut changed_b = node("B", "test.step", 2, None);
    changed_b.params =
        serde_json::from_value(json!({ "changed": true })).expect("the test's params read");
    let target_nodes = [
        node("trigger", "test.trigger", 0, None),
        node("A", "test.step", 1, None),
        changed_b,
        node("F", "test.step", 3, None),
    ];
    store_versions(&harness, (&nodes, &edges), (&target_nodes, &edges));
    park_on_f(&mut harness, nodes, &edges).await;

    resume(&harness, Some(target_version()))
        .await
        .expect("the re-pin is taken");
    harness
        .wait_until(|rows| run_status(rows) == "succeeded")
        .await;

    let a_steps = node_steps(&harness.rows, "A");
    assert_eq!(a_steps.len(), 1, "A's step is kept, not written again");
    let b_steps = node_steps(&harness.rows, "B");
    let b_tries: Vec<(i64, &str)> = b_steps
        .iter()
        .map(|(_, attempt, status, _)| (*attempt, status.as_str()))
        .collect();
    assert_eq!(
        b_tries,
        [(1, "succeeded"), (1, "succeeded")],
        "B runs again on the target"
    );
    assert_eq!(
        b_steps[1].3[0]["executionIndex"],
        json!(a_steps[0].0),
        "B runs again on A's kept step"
    );
    let f_tries: Vec<(i64, String)> = node_steps(&harness.rows, "F")
        .into_iter()
        .map(|(_, attempt, status, _)| (attempt, status))
        .collect();
    assert_eq!(
        f_tries,
        [(1, "failed".to_owned()), (2, "succeeded".to_owned())]
    );
}

/// A person's Resume of the scope's run, moving it to `version_repin` where one is given,
/// answered with the loop's reply.
pub(in crate::engine::tick::turns) async fn resume(
    harness: &Harness,
    version_repin: Option<WorkflowVersionId>,
) -> Result<Option<WorkflowVersionId>, RunResumeRefusal> {
    let (reply, replied) = oneshot::channel();
    let intake = RunResumeIntake {
        run_id: harness.scope.run_id,
        version_repin,
        reply,
    };
    harness
        .inbox
        .send(EngineTickInput::Resume(intake))
        .await
        .unwrap_or_else(|_| panic!("the loop takes the Resume"));
    timeout(WAIT, replied)
        .await
        .expect("the loop replies in time")
        .expect("the loop keeps the reply")
}

/// The stored body of a workflow whose trigger is the first of `nodes`.
fn body(nodes: &[WorkflowNode], edges: &[WorkflowEdge]) -> Value {
    json!({ "name": "Loop", "trigger": nodes[0], "nodes": nodes[1..], "edges": edges })
}

/// Stores the scope's workflow with its pinned version of `nodes` and `edges`, which the run
/// starts on, and its version 2, [`TARGET_VERSION_ID`], of `target_nodes` and `target_edges`.
pub(in crate::engine::tick::turns) fn store_versions(
    harness: &Harness,
    (nodes, edges): (&[WorkflowNode], &[WorkflowEdge]),
    (target_nodes, target_edges): (&[WorkflowNode], &[WorkflowEdge]),
) {
    let pinned = harness.scope.workflow_version_id.text();
    insert_workflow_version_body(
        &harness.rows,
        harness.scope.workflow_id.text().as_str(),
        pinned.as_str(),
        &body(nodes, edges),
    );
    insert_later_workflow_version(
        &harness.rows,
        pinned.as_str(),
        TARGET_VERSION_ID,
        2,
        &body(target_nodes, target_edges),
    );
}

/// The re-pin's target version.
pub(in crate::engine::tick::turns) fn target_version() -> WorkflowVersionId {
    WorkflowVersionId::new(TARGET_VERSION_ID).expect("the test's version id")
}

/// Each step of `node_id` in execution order: its execution index, its attempt, its status and
/// the steps that fed it.
fn node_steps(rows: &Connection, node_id: &str) -> Vec<(i64, i64, String, Value)> {
    rows.prepare(
        "SELECT execution_index, attempt, status, source_json FROM workflow_steps \
         WHERE node_id = ?1 ORDER BY execution_index",
    )
    .expect("the test reads the steps")
    .query_map(params![node_id], |row| {
        let sources: String = row.get(3)?;
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            serde_json::from_str(&sources).expect("a stored step's sources are JSON"),
        ))
    })
    .expect("the test reads the steps")
    .collect::<rusqlite::Result<_>>()
    .expect("the steps read")
}

/// The scope's run of `nodes` and `edges` started, its last node `F` failed and the run parked
/// on it.
async fn park_on_f(harness: &mut Harness, nodes: Vec<WorkflowNode>, edges: &[WorkflowEdge]) {
    harness
        .start(nodes, edges, vec![item(json!({ "n": 1 }))], |_| {})
        .await;
    harness
        .wait_until(|rows| step_column(rows, "F", "status").as_deref() == Some("running"))
        .await;
    harness.signal.go.notify_one();
    harness
        .wait_until(|rows| attempt_column(rows, "F", 1, "status").as_deref() == Some("failed"))
        .await;
    harness.wait_for_earlier_turns().await;
}
