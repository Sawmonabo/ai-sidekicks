mod first_to_arrive;
use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::workflow::definition::document::{WorkflowEdge, WorkflowNode};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::{WorkflowStepKey, WorkflowStepSource};

use super::{RunGraph, RunWalk, WalkTurn};
use crate::kinds::step_context::StepContext;
use crate::kinds::{
    NodeExecutor, NodeKindTable, PassThroughExecutor, StepFailure, StepOutcome, loop_test_kind,
    main_test_kind, test_kind,
};

/// A test executor whose step runs on its first main input with items, passing its inputs on.
struct FirstInputExecutor;

impl NodeExecutor for FirstInputExecutor {
    fn execute<'step>(
        &'step self,
        _context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move { Ok(StepOutcome::Outputs(inputs)) })
    }

    fn readies_on_first_input(&self, _node: &WorkflowNode) -> bool {
        true
    }
}

/// The kinds the tests' graphs use.
fn kinds() -> NodeKindTable {
    let kind = |name: &str, handles: (usize, usize)| {
        main_test_kind(name, "developer", handles, Box::new(PassThroughExecutor))
    };
    NodeKindTable::new(vec![
        kind("test.trigger", (0, 1)),
        kind("test.step", (1, 1)),
        kind("test.pair", (2, 2)),
        loop_test_kind(),
        kind("test.triple", (3, 1)),
        test_kind(
            json!({
                "kind": "test.first", "version": 1, "category": "developer",
                "displayName": "Test", "description": "A first-to-arrive test kind.",
                "icon": "test", "params": [], "outputsDeriveFromParams": false,
                "inputs": [
                    { "type": "tool", "id": "inputs/tool/0", "label": "T" },
                    { "type": "main", "id": "inputs/main/0", "label": "H" },
                    { "type": "main", "id": "inputs/main/1", "label": "H" },
                    { "type": "main", "id": "inputs/main/2", "label": "H" },
                ],
                "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "H" }],
            }),
            None,
            Box::new(FirstInputExecutor),
        ),
    ])
    .expect("the test kinds build")
}

/// A node `id` of `kind` at `order`, switched off when `is_disabled`.
fn node(id: &str, kind: &str, order: i64, is_disabled: bool) -> WorkflowNode {
    serde_json::from_value(json!({
        "id": id, "kind": kind, "kindVersion": 1, "name": id, "order": order, "params": {},
        "disabled": is_disabled,
    }))
    .expect("the test's node reads")
}

/// An edge from `source`'s main output `output` into `target`'s main input `input`.
fn edge(source: &str, output: usize, target: &str, input: usize) -> WorkflowEdge {
    serde_json::from_value(json!({
        "id": format!("{source}-{output}-{target}-{input}"),
        "source": source, "sourceHandle": format!("outputs/main/{output}"),
        "target": target, "targetHandle": format!("inputs/main/{input}"),
    }))
    .expect("the test's edge reads")
}

/// The run graph over `nodes`, the `trigger` among them, and `edges`, built from its own node map.
fn graph(nodes: Vec<WorkflowNode>, edges: &[WorkflowEdge]) -> Arc<RunGraph> {
    let nodes: HashMap<_, _> = nodes
        .into_iter()
        .map(|node| (node.id.clone(), node))
        .collect();
    let trigger = nodes
        .keys()
        .find(|id| id.as_str() == "trigger")
        .expect("the graph has a trigger")
        .clone();
    Arc::new(RunGraph::new(&nodes, &trigger, edges, &kinds()).expect("the graph builds"))
}

/// The id of the run every test walk keys its steps under.
fn run_id() -> WorkflowRunId {
    WorkflowRunId::new("0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e62").expect("a run id")
}

/// A walk over `nodes`, the `trigger` among them, and `edges`, with the turn that starts it.
fn start(nodes: Vec<WorkflowNode>, edges: &[WorkflowEdge]) -> (RunWalk, WalkTurn) {
    let mut walk = RunWalk::new(graph(nodes, edges), run_id());
    let turn = walk.start();
    (walk, turn)
}

/// The key of the step `turn` readied for `node_id`.
fn readied(turn: &WalkTurn, node_id: &str) -> WorkflowStepKey {
    turn.ready
        .iter()
        .find(|ready| ready.step.node_id.as_str() == node_id)
        .map(|ready| ready.step.clone())
        .expect("the turn readied the node")
}

/// A step's sources as `node:output@execution` each, `-` for an unfed slot, joined by spaces.
fn sources(sources: &[Option<WorkflowStepSource>]) -> String {
    sources
        .iter()
        .map(|source| {
            source.as_ref().map_or_else(
                || "-".to_owned(),
                |source| {
                    format!(
                        "{}:{}@{}",
                        source.node_id.as_str(),
                        source.output_index.get(),
                        source.execution_index.get()
                    )
                },
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Each answer of `turn` as one line: ready steps, then skipped ones, each with its node, run
/// index, execution index and sources as `node:output@execution`, `-` for an unfed slot.
fn describe(turn: &WalkTurn) -> Vec<String> {
    let ready = turn.ready.iter().map(|ready| {
        format!(
            "ready {} run {} exec {} from {}",
            ready.step.node_id.as_str(),
            ready.run_index,
            ready.step.execution_index.get(),
            sources(&ready.sources)
        )
    });
    let skipped = turn.skipped.iter().map(|skip| {
        format!(
            "skipped {} {:?} run {} exec {} from {} outputs {:?}",
            skip.step.node_id.as_str(),
            skip.reason,
            skip.run_index,
            skip.step.execution_index.get(),
            sources(&skip.sources),
            skip.output_lengths
        )
    });
    let wins = turn.wins.iter().map(|win| {
        let losers: Vec<String> = win
            .losers
            .iter()
            .map(|loser| format!("{}@{}", loser.node_id.as_str(), loser.execution_index.get()))
            .collect();
        format!(
            "win {} exec {} losers [{}]",
            win.deciding.node_id.as_str(),
            win.deciding.execution_index.get(),
            losers.join(" ")
        )
    });
    let canceled = turn.canceled.iter().map(|canceled| {
        format!(
            "canceled {} exec {}",
            canceled.step.node_id.as_str(),
            canceled.step.execution_index.get()
        )
    });
    ready.chain(skipped).chain(wins).chain(canceled).collect()
}
