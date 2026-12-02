//! A node run's start on its plan: the trigger reused or run by the items it was given, a node
//! the version lacks refused, and each reused output read back, split and kept in the run's
//! session.

use std::path::PathBuf;

use rstest::rstest;
use rusqlite::params;
use serde_json::{Value, json};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::control::WorkflowNodeExecuteScope;
use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunChainPlace;

use super::{Fixture, TestSession, VERSION_ID, item, runs_folders, session_id, start, started};
use crate::engine::start::node_run::NodeRunStartOutcome;
use crate::engine::start::{
    StartedRun, WorkflowRunStart, WorkflowRunStartError, WorkflowStartArrival,
};
use crate::runs::step_payload::write_step_payload;
use crate::test_rows::{
    EARLIER_RUN_ID, EarlierStep, earlier_key, set_payload_ref, store_earlier_run, test_node_id,
};

/// A session other than the one the node runs start in.
const OTHER_SESSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e62";

/// The version `start → A → B`, `A` of the two-output kind feeding `B` from its first output.
fn chain_body() -> Value {
    let edge = |source: &str, target: &str| {
        json!({
            "id": format!("{source}-{target}"), "source": source, "sourceHandle": "outputs/main/0",
            "target": target, "targetHandle": "inputs/main/0",
        })
    };
    let node = |id: &str, kind: &str, order: u32| {
        json!({
            "id": id, "kind": kind, "kindVersion": 1, "name": id, "order": order, "params": {},
        })
    };
    json!({
        "name": "Nightly",
        "trigger": node("start", "trigger.manual", 0),
        "nodes": [node("A", "test.split", 1), node("B", "human.approval", 2)],
        "edges": [edge("start", "A"), edge("A", "B")],
    })
}

/// The earlier run's steps, the trigger started on `trigger_items`, which it passed on.
fn chain_steps(trigger_items: Vec<WorkflowItem>) -> Vec<EarlierStep> {
    vec![
        ("start", 0, &[], vec![trigger_items]),
        ("A", 1, &[("start", 0)], vec![vec![named("A")], Vec::new()]),
        ("B", 2, &[("A", 1)], vec![vec![named("B")]]),
    ]
}

/// An item naming `name`.
fn named(name: &str) -> WorkflowItem {
    item(json!({ "name": name }))
}

/// An item tagged `tag`, large enough that two of them are kept as an artifact.
fn large(tag: &str) -> WorkflowItem {
    item(json!({ "tag": tag, "note": "x".repeat(40 * 1024) }))
}

/// A person's node run of the test's version, given `input`.
fn node_start(input: Option<Vec<WorkflowItem>>) -> WorkflowRunStart {
    WorkflowRunStart {
        input,
        ..start(
            WorkflowStartArrival::Person,
            WorkflowRunChainPlace::Starts {},
            Vec::new(),
        )
    }
}

/// The node run on `node_id` in `scope`.
fn node_run(node_id: &str, scope: WorkflowNodeExecuteScope) -> WorkflowNodeRun {
    WorkflowNodeRun {
        node_id: test_node_id(node_id),
        scope,
    }
}

/// The run a node run started, with the nodes its reply names as executed and as reused.
fn started_node_run(
    outcome: Result<NodeRunStartOutcome, WorkflowRunStartError>,
) -> (StartedRun, Vec<String>, Vec<String>) {
    let NodeRunStartOutcome {
        outcome,
        executed_node_ids,
        reused_node_ids,
    } = outcome.expect("the node run's start is not refused");
    let names = |node_ids: Vec<WorkflowNodeId>| {
        node_ids
            .iter()
            .map(|node_id| node_id.as_str().to_owned())
            .collect()
    };
    (
        started(Ok(outcome)),
        names(executed_node_ids),
        names(reused_node_ids),
    )
}

/// How many step rows run `run_id` holds.
fn step_rows(fixture: &Fixture, run_id: WorkflowRunId) -> i64 {
    fixture
        .rows
        .query_row(
            "SELECT COUNT(*) FROM workflow_steps WHERE workflow_run_id = ?1",
            [run_id.text().as_str()],
            |row| row.get(0),
        )
        .expect("the test counts the run's steps")
}

/// `A`'s two outputs, kept together as an artifact, are read back and split by their counts; one
/// kept in another session is stored again in the run's session, under the step that computed
/// it, and replayed from that copy, and one in the run's session is replayed as it is. Mutations:
/// hand `A` its items joined on one output; keep the other session's ref (no copy is written).
#[rstest]
#[case::another_session(false)]
#[case::the_run_session(true)]
#[tokio::test]
async fn a_reused_artifact_output_is_read_back_and_split(#[case] is_same_session: bool) {
    let fixture = Fixture::new(&chain_body(), TestSession::WithoutFolder, None).await;
    let outputs = vec![vec![large("kept")], vec![large("dropped")]];
    let mut steps = chain_steps(vec![named("given")]);
    steps[1].3 = outputs.clone();
    store_earlier_run(&fixture.rows, VERSION_ID, &steps);
    let earlier_session = if is_same_session {
        session_id()
    } else {
        SessionId::new(OTHER_SESSION_ID).expect("the other session's id")
    };
    fixture
        .rows
        .execute(
            "UPDATE workflow_runs SET session_id = ?1 WHERE id = ?2",
            params![earlier_session.text().as_str(), EARLIER_RUN_ID],
        )
        .expect("the test moves the earlier run to its session");
    let earlier_ref = write_step_payload(
        fixture.payloads.as_ref(),
        earlier_session,
        &earlier_key("A", 1),
        &outputs.concat(),
    )
    .await
    .expect("the earlier output is stored");
    set_payload_ref(&fixture.rows, "A", 1, "output_ref", &earlier_ref);

    let (run, ..) = started_node_run(
        fixture
            .starter
            .start_node_run(
                node_start(None),
                node_run("B", WorkflowNodeExecuteScope::FromHere),
            )
            .await,
    );

    let replayed = run.node_run.expect("a node run hands its seed on");
    let a = replayed
        .reused
        .iter()
        .find(|step| step.seed.node_id.as_str() == "A")
        .expect("A is replayed");
    assert_eq!(a.seed.record.outputs, outputs);
    assert_eq!(a.session_id, session_id());
    let writes = fixture.payloads.writes();
    if is_same_session {
        assert_eq!(writes.len(), 1);
        assert_eq!(a.seed.record.output_ref, earlier_ref);
    } else {
        assert_eq!(writes.len(), 2);
        let copy = &writes[1];
        assert_eq!(
            (copy.session_id, &copy.step, &copy.bytes),
            (session_id(), &earlier_key("A", 1), &writes[0].bytes)
        );
        let WorkflowPayloadRef::Artifact { artifact_id, .. } = a.seed.record.output_ref else {
            panic!("the copy is an artifact");
        };
        assert_eq!(artifact_id, copy.artifact_id);
    }
}

/// A reused output of another session that cannot be stored in the run's session fails the
/// start, which writes no run, no event and no folder. Mutation: in `store_in_session`, keep the
/// other session's ref when the copy fails (the run starts).
#[tokio::test]
async fn a_reused_output_not_stored_again_fails_the_start() {
    let fixture = Fixture::new(&chain_body(), TestSession::WithoutFolder, None).await;
    let outputs = vec![vec![large("kept")], vec![large("dropped")]];
    let mut steps = chain_steps(vec![named("given")]);
    steps[1].3 = outputs.clone();
    store_earlier_run(&fixture.rows, VERSION_ID, &steps);
    let other_session = SessionId::new(OTHER_SESSION_ID).expect("the other session's id");
    fixture
        .rows
        .execute(
            "UPDATE workflow_runs SET session_id = ?1 WHERE id = ?2",
            params![other_session.text().as_str(), EARLIER_RUN_ID],
        )
        .expect("the test moves the earlier run to its session");
    let earlier_ref = write_step_payload(
        fixture.payloads.as_ref(),
        other_session,
        &earlier_key("A", 1),
        &outputs.concat(),
    )
    .await
    .expect("the earlier output is stored");
    set_payload_ref(&fixture.rows, "A", 1, "output_ref", &earlier_ref);
    fixture.payloads.refuse_writes_past(1);

    let outcome = fixture
        .starter
        .start_node_run(
            node_start(None),
            node_run("B", WorkflowNodeExecuteScope::FromHere),
        )
        .await;

    assert!(matches!(
        outcome,
        Err(WorkflowRunStartError::ReusedOutputStore(_))
    ));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM workflow_runs"), 1);
    assert_eq!(fixture.count("SELECT COUNT(*) FROM session_events"), 0);
    assert_eq!(runs_folders(&fixture.data_folder()), Vec::<PathBuf>::new());
}
