use std::collections::HashMap;

use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDocumentHashedBody, WorkflowNode, WorkflowNodeId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::control::WorkflowNodeExecuteScope;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{WorkflowRunStatus, WorkflowStepStatus};
use sidekicks_contracts::workflow::run::step::record::{WorkflowPayloadRef, WorkflowStepKey};

use super::{PartialRunPlan, SettledStep, plan_partial_run};
use crate::definitions::versions::history::WorkflowVersions;
use crate::engine::tick::{RunGraph, RunPin};
use crate::kinds::{NodeKindTable, PassThroughExecutor, loop_test_kind, main_test_kind};
use crate::test_rows::{
    TEST_SESSION_ID, TestSettledStep, insert_later_workflow_version, insert_run,
    insert_settled_step, insert_workflow_version_body, test_node_id, test_step_sources,
    workflow_tables,
};

mod retry;
const DEFINITION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e01";
const FIRST_VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e11";
const SECOND_VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e12";
const FIRST_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e21";
const FIRST_PROJECT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e31";
const SECOND_PROJECT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e32";

/// An edge from `.0`'s main output `.1` into `.2`'s main input `.3`.
type Edge = (&'static str, usize, &'static str, usize);

/// The chain `T → A → B → C`, `B` taking a second main input that nothing feeds.
const CHAIN: &[Edge] = &[("T", 0, "A", 0), ("A", 0, "B", 0), ("B", 0, "C", 0)];

/// The kinds the tests' graphs use: a source with no input, a step, a step with two inputs, and a
/// loop whose second output starts its body.
fn kinds() -> NodeKindTable {
    let kind = |name: &str, handles: (usize, usize)| {
        main_test_kind(name, "developer", handles, Box::new(PassThroughExecutor))
    };
    NodeKindTable::new(vec![
        kind("test.trigger", (0, 1)),
        kind("test.step", (1, 1)),
        kind("test.pair", (2, 1)),
        loop_test_kind(),
    ])
    .expect("the test kinds build")
}

/// The node `id` of the test kind `kind` at `order`, with `members` written over its own.
fn node(id: &str, kind: &str, order: i64, members: &Value) -> Value {
    let mut node = json!({
        "id": id, "kind": kind, "kindVersion": 1, "name": id, "order": order, "params": {},
    });
    for (member, value) in members.as_object().expect("the members are an object") {
        node[member] = value.clone();
    }
    node
}

/// The chain's nodes `A`, `B` and `C`, with `members` written over the node `changed`.
fn chain_nodes(changed: &str, members: &Value) -> Vec<Value> {
    [("A", "test.step"), ("B", "test.pair"), ("C", "test.step")]
        .into_iter()
        .zip(1..)
        .map(|((id, kind), order)| {
            let members = if id == changed {
                members.clone()
            } else {
                json!({})
            };
            node(id, kind, order, &members)
        })
        .collect()
}

/// The chain's nodes `A`, `B` and `C` as they stand.
fn chain() -> Vec<Value> {
    chain_nodes("", &json!({}))
}

/// `body` read as the hashed body a version stores.
fn parsed(body: &Value) -> WorkflowDocumentHashedBody {
    serde_json::from_value(body.clone()).expect("the test's body reads")
}

/// The run graph of `body`, its trigger among its nodes.
fn graph_of(body: &WorkflowDocumentHashedBody) -> RunGraph {
    let nodes: HashMap<WorkflowNodeId, WorkflowNode> =
        std::iter::once(WorkflowNode::from(&body.trigger))
            .chain(body.nodes.iter().cloned())
            .map(|node| (node.id.clone(), node))
            .collect();
    RunGraph::new(&nodes, &body.trigger.id, &body.edges, &kinds()).expect("the graph builds")
}

/// The workflow's body: the trigger `T` and `nodes`, joined by `edges`.
fn body(nodes: &[Value], edges: &[Edge]) -> Value {
    json!({
        "name": "Nightly",
        "trigger": {
            "id": "T", "kind": "test.trigger", "kindVersion": 1, "name": "T", "order": 0,
            "params": {},
        },
        "nodes": nodes,
        "edges": edges
            .iter()
            .map(|(source, output, target, input)| json!({
                "id": format!("{source}-{output}-{target}-{input}"),
                "source": source, "sourceHandle": format!("outputs/main/{output}"),
                "target": target, "targetHandle": format!("inputs/main/{input}"),
            }))
            .collect::<Vec<_>>(),
    })
}

/// The workflow with version 1 holding `first` and version 2 holding `second`.
fn store_versions(connection: &Connection, first: &Value, second: &Value) {
    insert_workflow_version_body(connection, DEFINITION_ID, FIRST_VERSION_ID, first);
    insert_later_workflow_version(connection, FIRST_VERSION_ID, SECOND_VERSION_ID, 2, second);
}

/// The first attempt of `node_id`'s step at `execution_index`, settled at `status` at
/// `finished_at`, fed by `sources`, holding no items on its one main output.
fn settled_row<'step>(
    node_id: &'step str,
    execution_index: u32,
    status: WorkflowStepStatus,
    finished_at: &'step str,
    sources: &'step [(&'step str, u32)],
) -> TestSettledStep<'step> {
    TestSettledStep {
        node_id,
        attempt: 1,
        execution_index,
        status,
        finished_at,
        sources,
        output_item_counts: &[0],
        pin_hash: None,
        reused_from: None,
    }
}

/// Stores a finished run `run_id` of `version_id`.
fn store_run(connection: &Connection, run_id: &str, version_id: &str) {
    insert_run(
        connection,
        run_id,
        version_id,
        WorkflowRunStatus::Succeeded,
        "2026-10-02T00:00:00.000Z",
        Some("2026-10-02T01:00:00.000Z"),
    );
}

/// The settled step a test expects: run `run_id`'s succeeded first attempt at `execution_index` of
/// `node_id`, on `version_id`, fed by `sources`, giving no pin and reusing no step.
fn settled(
    run_id: &str,
    node_id: &str,
    execution_index: u64,
    version_id: &str,
    sources: &[(&str, u32)],
) -> SettledStep {
    SettledStep {
        step: WorkflowStepKey {
            workflow_run_id: WorkflowRunId::new(run_id).expect("the test's run id"),
            node_id: test_node_id(node_id),
            attempt: SafeInt::new(1).expect("an attempt"),
            execution_index: SafeInt::new(execution_index).expect("an execution index"),
        },
        status: WorkflowStepStatus::Succeeded,
        workflow_version_id: WorkflowVersionId::new(version_id).expect("the test's version id"),
        session_id: SessionId::new(TEST_SESSION_ID).expect("the test's session id"),
        sources: serde_json::from_value(test_step_sources(sources)).expect("the sources read"),
        input_ref: WorkflowPayloadRef::Inline { items: Vec::new() },
        output_ref: WorkflowPayloadRef::Inline { items: Vec::new() },
        output_item_counts: vec![SafeInt::new(0).expect("a count")],
        pin_hash: None,
        reused_from: None,
        cancellation_reason: None,
    }
}

/// A step a test run stores at its position in the run, which is its execution index: its node,
/// the `(node, execution index)` that fed each slot, its attempt and status, the pin it ran on and
/// the `(run, execution index, version)` of the step it reused.
#[derive(Clone, Copy)]
struct RunRow<'row> {
    node_id: &'row str,
    sources: &'row [(&'row str, u32)],
    attempt: u32,
    status: WorkflowStepStatus,
    pin_hash: Option<&'row str>,
    reused_from: Option<(&'row str, u32, &'row str)>,
}

/// The succeeded first attempt of `node_id` fed by `sources`, giving no pin and reusing no step.
fn row<'row>(node_id: &'row str, sources: &'row [(&'row str, u32)]) -> RunRow<'row> {
    RunRow {
        node_id,
        sources,
        attempt: 1,
        status: WorkflowStepStatus::Succeeded,
        pin_hash: None,
        reused_from: None,
    }
}

/// Stores run `run_id` of `version_id` with `rows`, each at its position as its execution index,
/// ended in that order within `minute`, so a run stored with a later minute holds the newer steps.
fn store_run_rows(
    connection: &Connection,
    run_id: &str,
    version_id: &str,
    minute: u32,
    rows: &[RunRow<'_>],
) {
    store_run(connection, run_id, version_id);
    for (row, execution_index) in rows.iter().zip(0..) {
        let finished_at = format!("2026-10-02T00:{minute:02}:{execution_index:02}.000Z");
        let step = TestSettledStep {
            attempt: row.attempt,
            pin_hash: row.pin_hash,
            reused_from: row.reused_from,
            ..settled_row(
                row.node_id,
                execution_index,
                row.status,
                &finished_at,
                row.sources,
            )
        };
        insert_settled_step(connection, run_id, &step);
    }
}

/// Stores run `run_id` of `version_id` with one succeeded step per `(node, sources)` of `steps`,
/// as [`store_run_rows`] stores them.
fn store_run_steps(
    connection: &Connection,
    run_id: &str,
    version_id: &str,
    minute: u32,
    steps: &[(&str, &[(&str, u32)])],
) {
    let rows: Vec<RunRow<'_>> = steps
        .iter()
        .map(|&(node_id, sources)| row(node_id, sources))
        .collect();
    store_run_rows(connection, run_id, version_id, minute, &rows);
}

/// The chain's four steps in one run, each fed by the step before it.
const CHAIN_STEPS: &[(&str, &[(&str, u32)])] = &[
    ("T", &[]),
    ("A", &[("T", 0)]),
    ("B", &[("A", 1)]),
    ("C", &[("B", 2)]),
];

/// A node of a plan's list with the run its step came from.
type KeptStep = (String, WorkflowRunId);

/// The plan of a partial run of version 2, whose body is `target_body`, on `target` over `scope`,
/// given `pins`.
fn planned(
    connection: &Connection,
    target_body: &Value,
    target: &str,
    scope: WorkflowNodeExecuteScope,
    pins: &HashMap<WorkflowNodeId, RunPin>,
) -> PartialRunPlan {
    let version = WorkflowVersions::new(connection)
        .read_version(WorkflowVersionId::new(SECOND_VERSION_ID).expect("the test's version id"))
        .expect("the target version reads");
    let graph = graph_of(&parsed(target_body));
    plan_partial_run(
        connection,
        &version,
        &graph,
        &test_node_id(target),
        scope,
        pins,
        None,
    )
    .expect("the plan reads")
}

/// `plan` as the nodes it executes, each reused node and each node read as prior input, the last
/// two each with the run its steps came from.
fn kept_runs(plan: PartialRunPlan) -> (Vec<String>, Vec<KeptStep>, Vec<KeptStep>) {
    let PartialRunPlan {
        executed,
        reused,
        inputs,
    } = plan;
    let kept = |nodes: Vec<(WorkflowNodeId, Vec<SettledStep>)>| -> Vec<KeptStep> {
        nodes
            .into_iter()
            .map(|(node_id, steps)| {
                let run_id = steps
                    .first()
                    .expect("a kept node has steps")
                    .step
                    .workflow_run_id;
                (node_id.as_str().to_owned(), run_id)
            })
            .collect()
    };
    (
        executed
            .iter()
            .map(|node_id| node_id.as_str().to_owned())
            .collect(),
        kept(reused),
        kept(inputs),
    )
}

/// The plan of a partial run of version 2, whose body is `target_body`, on `target` over `scope`
/// with no pins, as [`kept_runs`] lists it.
fn plan(
    connection: &Connection,
    target_body: &Value,
    target: &str,
    scope: WorkflowNodeExecuteScope,
) -> (Vec<String>, Vec<KeptStep>, Vec<KeptStep>) {
    kept_runs(planned(
        connection,
        target_body,
        target,
        scope,
        &HashMap::new(),
    ))
}

/// The ids `ids` as a plan lists them.
fn names(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|&id| id.to_owned()).collect()
}

/// `ids`, each keeping its step from run `run_id`.
fn reused_from(run_id: &str, ids: &[&str]) -> Vec<KeptStep> {
    let run_id = WorkflowRunId::new(run_id).expect("the test's run id");
    ids.iter().map(|&id| (id.to_owned(), run_id)).collect()
}

/// A node run reuses steps only from runs that worked in its repository: the earlier run's session
/// works in the first project, so a run in that project reuses its steps and a run in another
/// project finds nothing to reuse and executes every covered node. Mutation: drop the repository
/// filter from the source run's read (the other project's run reuses `T`, `A` and `B`).
#[rstest]
#[case::the_same_repository(FIRST_PROJECT_ID, &["C"], &["T", "A", "B"])]
#[case::another_repository(SECOND_PROJECT_ID, &["T", "A", "B", "C"], &[])]
fn a_node_run_reuses_steps_only_from_its_repository(
    #[case] project_id: &str,
    #[case] executed: &[&str],
    #[case] reused: &[&str],
) {
    let connection = workflow_tables();
    let chain = body(&chain(), CHAIN);
    store_versions(&connection, &chain, &chain);
    store_run_steps(&connection, FIRST_RUN_ID, FIRST_VERSION_ID, 1, CHAIN_STEPS);
    connection
        .execute_batch(&format!(
            "INSERT INTO projects (id, name, slug, folder_path, state, setup, created_at, \
             updated_at) VALUES ('{FIRST_PROJECT_ID}', 'app', 'app', '/app', 'active', '{{}}', \
             '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z');
             INSERT INTO session_create_requests (client_idempotency_key, session_id, project_id, \
             execution_mode, provider_account_id) VALUES ('{TEST_SESSION_ID}', \
             '{TEST_SESSION_ID}', '{FIRST_PROJECT_ID}', 'boundRoot', 'account-a')"
        ))
        .expect("the earlier run's session works in the first project");
    let version = WorkflowVersions::new(&connection)
        .read_version(WorkflowVersionId::new(SECOND_VERSION_ID).expect("the test's version id"))
        .expect("the target version reads");
    let project = ProjectId::new(project_id).expect("the test's project id");
    let planned = plan_partial_run(
        &connection,
        &version,
        &graph_of(&parsed(&chain)),
        &test_node_id("C"),
        WorkflowNodeExecuteScope::FromHere,
        &HashMap::new(),
        Some(&project),
    )
    .expect("the plan reads");
    assert_eq!(
        kept_runs(planned),
        (
            names(executed),
            reused_from(FIRST_RUN_ID, reused),
            Vec::new()
        )
    );
}
