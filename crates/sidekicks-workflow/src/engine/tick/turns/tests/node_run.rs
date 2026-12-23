//! A node run in the tick's loop: its walk seeded with the earlier steps it reuses, their skips
//! and the steps they ready in one write, kept to the places it covers with its target sealed, and
//! a reused payload given its own manifest in this run.

use std::collections::HashMap;

use rstest::rstest;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowEdge, WorkflowNode, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::control::WorkflowNodeExecuteScope;
use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey};

use super::harness::{Harness, edge, item, large_items, node, step_column};
use crate::definitions::versions::history::WorkflowVersions;
use crate::engine::partial_run::{PartialRunPlan, plan_partial_run};
use crate::engine::tick::RunGraph;
use crate::engine::tick::commit::StoredRunVariable;
use crate::engine::waits::PersonWaitAnswer;
use crate::runs::step_payload::write_step_payload;
use crate::test_rows::{
    EARLIER_RUN_ID, EarlierStep, TEST_SESSION_ID, earlier_key, set_payload_ref, store_earlier_run,
    test_node_id,
};

/// Replayed inputs, outputs and assignments survive independently of the earlier run. A downstream
/// expression sees the assignment both live and after restart without keeping it again.
#[rstest]
#[case::another_session_after_restart(false, true)]
#[case::the_same_session(true, false)]
#[tokio::test]
async fn a_replayed_step_has_its_own_payload_references(
    #[case] is_same_session: bool,
    #[case] restarts: bool,
) {
    let mut harness = Harness::new(None).await;
    let version_id = harness.scope.workflow_version_id;
    let this_session = harness.scope.session_id;
    let earlier_session = if is_same_session {
        this_session
    } else {
        SessionId::new(TEST_SESSION_ID).expect("the test's session id")
    };
    let mut stored = Vec::new();
    let assignments = vec![item(json!(StoredRunVariable {
        name: "report".to_owned(),
        value: json!({ "title": "Earlier", "text": "x".repeat(70 * 1024) }),
        is_kept: true,
    }))];
    for items in [large_items(), large_items(), assignments] {
        let stored_ref = write_step_payload(
            harness.payloads.as_ref(),
            earlier_session,
            &earlier_key("A", 1),
            &items,
        )
        .await
        .expect("the earlier payload is stored");
        stored.push(stored_ref);
    }
    start_node_run(
        &harness,
        chain(),
        node_run("B", WorkflowNodeExecuteScope::FromHere),
        |rows| {
            let mut steps = chain_steps();
            steps[1].3 = vec![large_items()];
            store_earlier_run(rows, version_id.text().as_str(), &steps);
            set_payload_ref(rows, "A", 1, "output_ref", &stored[0]);
            set_payload_ref(rows, "A", 1, "input_ref", &stored[1]);
            set_payload_ref(rows, "A", 1, "run_variables_ref", &stored[2]);
            rows.execute(
                "UPDATE workflow_runs SET session_id = ?1 WHERE id = ?2",
                params![earlier_session.text().as_str(), EARLIER_RUN_ID],
            )
            .expect("the test moves the earlier run to its session");
        },
    )
    .await;

    harness
        .wait_until(|rows| step_column(rows, "W", "status").as_deref() == Some("waiting"))
        .await;
    if restarts {
        harness.restart(Vec::new()).await;
    }
    let reply = PersonWaitAnswer::Reply(NonEmptyText::new("Yes".to_owned()).expect("a reply"));
    let answered = harness.answer(harness.wait_id("W"), reply, None).await;
    assert_eq!(answered.expect("the loop replies"), Ok(()));
    assert_eq!(ended(&mut harness).await, "succeeded");
    assert_eq!(ran(&harness), ["W", "B"]);
    assert_eq!(
        column(&harness, "B", "status").as_deref(),
        Some("succeeded")
    );
    let WorkflowPayloadRef::Inline { items } = payload_ref(&harness, "B", "output_ref") else {
        panic!("the evaluated title fits inline");
    };
    assert_eq!(items[0].json.0, json!({ "title": "Earlier" }));
    let kept: bool = harness.rows.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_node_state WHERE node_id = '' AND key = 'report')",
        [],
        |row| row.get(0),
    ).expect("the test reads kept values");
    assert!(
        !kept,
        "replaying the assignment must leave cleared values cleared"
    );
    assert_copies(&harness);

    let stranded_key = WorkflowStepKey {
        workflow_run_id: WorkflowRunId::new("019a2b3c-0000-7000-8000-00000000c0de")
            .expect("a run id no row holds"),
        ..earlier_key("T", 0)
    };
    // A start stores it under its reservation, and the stop comes before its run's row.
    let stranded = harness
        .start_payloads(stranded_key.workflow_run_id)
        .store(&stranded_key, &large_items())
        .await
        .expect("the stranded payload is reserved and stored");
    let WorkflowPayloadRef::Artifact {
        artifact_id: stranded_id,
        ..
    } = stranded
    else {
        panic!("the stranded payload is an artifact");
    };
    harness.restart(Vec::new()).await;
    assert_eq!(
        harness.payloads.deletes(),
        [stranded_id],
        "only the payload nothing names is deleted"
    );
}

fn assert_copies(harness: &Harness) {
    let writes = harness.payloads.writes();
    let references = ["output_ref", "input_ref", "run_variables_ref"]
        .map(|column| payload_ref(harness, "A", column));
    let earlier_a = earlier_key("A", 1);
    let copies: Vec<_> = writes
        .iter()
        .skip(references.len())
        .filter(|kept| kept.step == earlier_a)
        .collect();
    assert_eq!(copies.len(), references.len());
    for ((copy, original), copied_ref) in copies.iter().zip(&writes).zip(references) {
        assert_eq!(
            (copy.session_id, copy.owner, &copy.step, &copy.bytes),
            (
                harness.scope.session_id,
                harness.scope.run_id,
                &earlier_a,
                &original.bytes
            )
        );
        let WorkflowPayloadRef::Artifact { artifact_id, .. } = copied_ref else {
            panic!("the copy is an artifact");
        };
        assert_eq!(artifact_id, copy.artifact_id);
        assert_ne!(artifact_id, original.artifact_id);
    }
}

/// The chain `T → A → W → B → C`. The reply at W lets the test restart before B evaluates.
fn chain() -> (Vec<WorkflowNode>, Vec<WorkflowEdge>) {
    let mut target = node("B", "test.params", 3, None);
    target.params = serde_json::from_value(json!({ "title": "={{ $vars.report.title }}" }))
        .expect("the target's parameters read");
    let nodes = vec![
        node("T", "test.trigger", 0, None),
        node("A", "test.keep", 1, None),
        node("W", "test.ask", 2, None),
        target,
        node("C", "test.step", 4, None),
    ];
    let edges = vec![
        edge("T", "A", 0),
        edge("A", "W", 0),
        edge("W", "B", 0),
        edge("B", "C", 0),
    ];
    (nodes, edges)
}

/// The earlier run's steps of the chain, each output one item naming its node.
fn chain_steps() -> Vec<EarlierStep> {
    vec![
        ("T", 0, &[], vec![vec![named("T")]]),
        ("A", 1, &[("T", 0)], vec![vec![named("A")]]),
    ]
}

/// An item naming `node_id`.
fn named(node_id: &str) -> WorkflowItem {
    item(json!({ "node": node_id }))
}

/// The node run on `node_id` in `scope`.
fn node_run(node_id: &str, scope: WorkflowNodeExecuteScope) -> WorkflowNodeRun {
    WorkflowNodeRun {
        node_id: test_node_id(node_id),
        scope,
    }
}

/// The plan the start makes of `node_run` of version `version_id` over the stored rows and
/// `graph`, with no pins, reusing runs that worked in no project's repository.
fn plan(
    rows: &Connection,
    graph: &RunGraph,
    version_id: WorkflowVersionId,
    node_run: &WorkflowNodeRun,
) -> PartialRunPlan {
    let version = WorkflowVersions::new(rows)
        .read_version(version_id)
        .expect("the run's version reads");
    let pins = HashMap::new();
    let (target, scope) = (&node_run.node_id, node_run.scope);
    plan_partial_run(rows, &version, graph, target, scope, &pins, None).expect("the plan reads")
}

/// Starts `node_run` over `nodes` and `edges` once `before` stored the earlier run, on the plan
/// the start makes of it.
async fn start_node_run(
    harness: &Harness,
    (nodes, edges): (Vec<WorkflowNode>, Vec<WorkflowEdge>),
    node_run: WorkflowNodeRun,
    before: impl FnOnce(&Connection),
) {
    let version_id = harness.scope.workflow_version_id;
    let planned = node_run.clone();
    harness
        .start_node_run(nodes, &edges, node_run, |rows, graph| {
            before(rows);
            plan(rows, graph, version_id, &planned)
        })
        .await;
}

/// `column` of this run's step of `node_id`, `None` while it has no row.
fn column(harness: &Harness, node_id: &str, column: &str) -> Option<String> {
    harness
        .rows
        .query_row(
            &format!(
                "SELECT {column} FROM workflow_steps WHERE workflow_run_id = ?1 AND node_id = ?2"
            ),
            params![harness.scope.run_id.text().as_str(), node_id],
            |row| row.get(0),
        )
        .optional()
        .expect("the test reads this run's step")
}

/// `column` of this run's step of `node_id` read as a payload ref.
fn payload_ref(harness: &Harness, node_id: &str, column_name: &str) -> WorkflowPayloadRef {
    serde_json::from_str(&column(harness, node_id, column_name).expect("the step has a row"))
        .expect("a stored payload ref reads")
}

/// Waits until this run has ended and every turn it took is over, and answers how it ended.
async fn ended(harness: &mut Harness) -> String {
    let run_id = harness.scope.run_id.text().as_str().to_owned();
    let status = move |rows: &Connection| -> Option<String> {
        rows.query_row(
            "SELECT status FROM workflow_runs WHERE id = ?1 AND finished_at IS NOT NULL",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .expect("the test reads the run")
    };
    harness.wait_until(|rows| status(rows).is_some()).await;
    harness.wait_for_earlier_turns().await;
    status(&harness.rows).expect("the run ended")
}

/// The nodes whose steps reached their executors, in the order they started.
fn ran(harness: &Harness) -> Vec<String> {
    harness
        .events()
        .into_iter()
        .filter(|(_, event_type, ..)| event_type == "workflow.phase.started")
        .map(|(.., payload)| payload["nodeId"].as_str().expect("a node id").to_owned())
        .collect()
}
