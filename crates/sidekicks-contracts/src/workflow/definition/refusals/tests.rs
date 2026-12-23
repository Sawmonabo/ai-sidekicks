use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{WorkflowConnectionCheckInput, WorkflowGraphCheckInput};
// The checks' JSON entry points are built only with the feature that exports them to the page, so
// the cases that call them run with it; the input read below runs in every build.
#[cfg(feature = "workflow-check-wasm")]
use crate::workflow::definition::check::{
    check_workflow_connection_json, check_workflow_graph_json,
};
use crate::workflow::definition::document::node;
use crate::workflow::kind::WorkflowNodeKindCategory;

#[cfg(feature = "workflow-check-wasm")]
#[rstest]
#[case::a_cycle_of_main_edges(
    json!([node("a", "agent.run"), node("b", "agent.run")]),
    json!([main_edge("t", "a"), main_edge("a", "b"), main_edge("b", "a")]),
    json!([{ "rule": "cycle", "nodeIds": ["a", "b"] }]),
)]
#[case::an_edge_back_into_a_loop_closes_its_body(
    json!([node("l", "flow.loopItems"), node("x", "agent.run")]),
    json!([
        main_edge("t", "l"),
        edge("l", "outputs/main/1", "x", "inputs/main/0"),
        main_edge("x", "l"),
    ]),
    json!([]),
)]
#[case::a_tool_is_reached_through_the_agent_it_serves(
    json!([node("a", "agent.run"), node("m", "developer.mcpTool")]),
    json!([main_edge("t", "a"), edge("m", "outputs/tool/0", "a", "inputs/tool/0")]),
    json!([]),
)]
#[case::an_input_past_its_connection_limit(
    json!([node("a", "agent.run"), node("n", "output.notify")]),
    json!([main_edge("t", "a"), main_edge("t", "n"), main_edge("a", "n")]),
    json!([{ "rule": "inputConnectionsExceeded", "nodeIds": ["n", "a"] }]),
)]
#[case::a_kind_the_catalog_does_not_list_keeps_only_the_handle_grammar(
    json!([node("u", "custom.thing"), node("a", "agent.run")]),
    json!([
        edge("t", "outputs/main/0", "u", "inputs/main/3"),
        edge("u", "outputs/weird/0", "a", "inputs/main/0"),
    ]),
    json!([{ "rule": "handleTypeUnknown", "nodeIds": ["u", "a"] }]),
)]
#[case::a_repeated_edge(
    json!([node("a", "agent.run"), node("b", "agent.run")]),
    json!([main_edge("t", "a"), main_edge("a", "b"), repeated_main_edge("a", "b")]),
    json!([{ "rule": "edgeDuplicate", "nodeIds": ["a", "b"] }]),
)]
fn the_graph_check_finds_what_the_save_refuses(
    #[case] nodes: Value,
    #[case] edges: Value,
    #[case] findings: Value,
) {
    let input = graph(&node("t", "trigger.manual"), &nodes, &edges);
    assert_eq!(graph_findings(&input), findings);
}

// The connection check answers only what the dragged edge adds: its own rules, the cycle it
// closes, the input limit it passes, never a finding the document already holds, and no cycle for
// the edge that closes a loop body. An edge joining a cycle or an input limit the document already
// breaks, or repeating a bad edge it already holds, is still refused. A tool edge can only close
// a cycle on itself. Refused edges count toward no limit, and only the target's limit is checked.
#[cfg(feature = "workflow-check-wasm")]
#[rstest]
#[case::a_connection_closing_a_cycle(
    json!([node("a", "agent.run"), node("b", "agent.run")]),
    json!([main_edge("t", "a"), main_edge("a", "b")]),
    main_edge("b", "a"),
    json!([{ "rule": "cycle", "nodeIds": ["a", "b"] }]),
)]
#[case::a_connection_closing_a_loop_body(
    json!([node("l", "flow.loopItems"), node("x", "agent.run")]),
    json!([main_edge("t", "l"), edge("l", "outputs/main/1", "x", "inputs/main/0")]),
    main_edge("x", "l"),
    json!([]),
)]
#[case::a_connection_past_an_input_limit(
    json!([node("a", "agent.run"), node("n", "output.notify")]),
    json!([main_edge("t", "a"), main_edge("t", "n")]),
    main_edge("a", "n"),
    json!([{ "rule": "inputConnectionsExceeded", "nodeIds": ["n", "a"] }]),
)]
#[case::a_finding_the_document_already_holds(
    json!([node("a", "agent.run"), node("b", "agent.run")]),
    json!([main_edge("a", "b"), main_edge("b", "a")]),
    main_edge("t", "a"),
    json!([]),
)]
#[case::a_connection_into_an_input_already_past_its_limit(
    json!([node("l", "flow.loopItems"), node("n", "output.notify")]),
    json!([main_edge("t", "l"), main_edge("t", "n"), main_edge("l", "n")]),
    edge("l", "outputs/main/1", "n", "inputs/main/0"),
    json!([{ "rule": "inputConnectionsExceeded", "nodeIds": ["n", "l"] }]),
)]
#[case::a_bad_connection_the_document_already_holds(
    json!([node("a", "agent.run"), node("b", "agent.run")]),
    json!([main_edge("t", "a"), main_edge("b", "t")]),
    main_edge("b", "t"),
    json!([{ "rule": "edgeIntoTrigger", "nodeIds": ["b", "t"] }]),
)]
#[case::a_refused_connection_into_an_input_already_past_its_limit(
    json!([node("a", "agent.run"), node("n", "output.notify"), node("m", "developer.mcpTool")]),
    json!([main_edge("t", "a"), main_edge("t", "n"), main_edge("a", "n")]),
    edge("m", "outputs/tool/0", "n", "inputs/main/0"),
    json!([{ "rule": "handleTypeMismatch", "nodeIds": ["m", "n"] }]),
)]
#[case::an_accepted_connection_beside_an_input_already_past_its_limit(
    json!([node("a", "agent.run"), node("b", "agent.run"), node("n", "output.notify")]),
    json!([main_edge("t", "a"), main_edge("t", "n"), main_edge("a", "n")]),
    main_edge("a", "b"),
    json!([]),
)]
#[case::a_refused_edge_the_document_holds_counts_toward_no_limit(
    json!([node("a", "agent.run"), node("n", "output.notify"), node("m", "developer.mcpTool")]),
    json!([main_edge("t", "a"), edge("m", "outputs/tool/0", "n", "inputs/main/0")]),
    main_edge("a", "n"),
    json!([]),
)]
#[case::a_connection_repeating_an_edge(
    json!([node("a", "agent.run"), node("b", "agent.run")]),
    json!([main_edge("t", "a"), main_edge("a", "b")]),
    repeated_main_edge("a", "b"),
    json!([{ "rule": "edgeDuplicate", "nodeIds": ["a", "b"] }]),
)]
// The edge `l-n` dragged off one handle onto another stands in place of the copy it moved from.
fn the_connection_check_refuses_what_the_edge_adds(
    #[case] nodes: Value,
    #[case] edges: Value,
    #[case] connection: Value,
    #[case] findings: Value,
) {
    let mut input = graph(&node("t", "trigger.manual"), &nodes, &edges);
    input["edge"] = connection;
    let found = check_workflow_connection_json(&input.to_string()).expect("the input reads");
    let found: Value = serde_json::from_str(&found).expect("the findings are JSON");
    assert_eq!(found, findings);
}

/// Under a trigger whose `Repository` is `None`, the steps that need a repository are marked in
/// document order; a named `Repository`, disabled steps or a trigger with no `Repository` give no
/// finding. Mutations: the param's value ignored; a disabled node counted; the node that needs none
/// listed; the nodes sorted by id; a finding under a trigger with no `Repository`.
#[cfg(feature = "workflow-check-wasm")]
#[rstest]
#[case::repository_none(
    "trigger.manual",
    json!({}),
    false,
    json!([{ "rule": "repositoryRequired", "nodeIds": ["b", "a"] }]),
)]
#[case::repository_named(
    "trigger.manual",
    json!({ "repository": "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e74" }),
    false,
    json!([]),
)]
#[case::the_needing_steps_disabled("trigger.manual", json!({}), true, json!([]))]
#[case::a_trigger_with_no_repository("trigger.chat", json!({}), false, json!([]))]
fn the_repository_rule_marks_the_steps_that_need_one(
    #[case] trigger_kind: &str,
    #[case] trigger_params: Value,
    #[case] is_disabled: bool,
    #[case] findings: Value,
) {
    let mut trigger = node("t", trigger_kind);
    trigger["params"] = trigger_params;
    let mut needing = [node("b", "developer.git"), node("a", "developer.git")];
    if is_disabled {
        for step in &mut needing {
            step["disabled"] = json!(true);
        }
    }
    let [b, a] = needing;
    let input = graph(
        &trigger,
        &json!([b, a, node("c", "agent.run")]),
        &json!([
            main_edge("t", "b"),
            main_edge("t", "a"),
            main_edge("t", "c")
        ]),
    );
    assert_eq!(graph_findings(&input), findings);
}

// Killed by `node_handles` typed as a plain map: the member `__proto__` would then read and its
// handles reach the check.
#[rstest]
#[case::the_graph_check(|mut input: Value| {
    input.as_object_mut().expect("an object").remove("edge");
    serde_json::from_value::<WorkflowGraphCheckInput>(input).is_err()
})]
#[case::the_connection_check(|input: Value| {
    serde_json::from_value::<WorkflowConnectionCheckInput>(input).is_err()
})]
fn a_prototype_member_among_the_node_handles_does_not_read(
    #[case] does_not_read: fn(Value) -> bool,
) {
    let mut input = graph(
        &node("t", "trigger.manual"),
        &json!([node("a", "agent.run")]),
        &json!([]),
    );
    input["edge"] = main_edge("t", "a");
    assert!(!does_not_read(input.clone()), "the legitimate graph reads");
    input["nodeHandles"]["__proto__"] = input["nodeHandles"]["a"].clone();
    assert!(does_not_read(input));
}

fn edge(source: &str, source_handle: &str, target: &str, target_handle: &str) -> Value {
    json!({
        "id": format!("{source}-{target}"),
        "source": source,
        "sourceHandle": source_handle,
        "target": target,
        "targetHandle": target_handle,
    })
}

fn main_edge(source: &str, target: &str) -> Value {
    edge(source, "outputs/main/0", target, "inputs/main/0")
}

// A second `main` edge joining the same handles, under an id of its own.
#[cfg(feature = "workflow-check-wasm")]
fn repeated_main_edge(source: &str, target: &str) -> Value {
    let mut repeated = main_edge(source, target);
    repeated["id"] = json!(format!("{source}-{target}-again"));
    repeated
}

// The handles of the kinds the cases place; any other kind is one the catalog does not list. The
// manual trigger's `Repository` is its `repository` param, the chat trigger has none, and only
// `developer.git` needs a repository.
fn handles_of(kind: &str) -> Option<Value> {
    let main_in = json!({ "type": "main", "id": "inputs/main/0", "label": "In" });
    let limited_in =
        json!({ "type": "main", "id": "inputs/main/0", "label": "In", "maxConnections": 1 });
    let main_out = json!({ "type": "main", "id": "outputs/main/0", "label": "Out" });
    let (category, inputs, outputs) = match kind {
        "trigger.manual" | "trigger.chat" => (
            WorkflowNodeKindCategory::Trigger,
            json!([]),
            json!([main_out]),
        ),
        "developer.git" => (
            WorkflowNodeKindCategory::Developer,
            json!([main_in]),
            json!([main_out]),
        ),
        "agent.run" => (
            WorkflowNodeKindCategory::Agent,
            json!([main_in, { "type": "tool", "id": "inputs/tool/0", "label": "Tools" }]),
            json!([main_out]),
        ),
        "developer.mcpTool" => (
            WorkflowNodeKindCategory::Developer,
            json!([]),
            json!([{ "type": "tool", "id": "outputs/tool/0", "label": "Tool" }]),
        ),
        "flow.loopItems" => (
            WorkflowNodeKindCategory::Flow,
            json!([main_in]),
            json!([main_out, { "type": "main", "id": "outputs/main/1", "label": "Each" }]),
        ),
        "output.notify" => (
            WorkflowNodeKindCategory::Output,
            json!([
                limited_in,
                { "type": "main", "id": "inputs/main/1", "label": "Also", "maxConnections": 1 }
            ]),
            json!([]),
        ),
        _ => return None,
    };
    let mut handles = json!({
        "category": category,
        "canPin": matches!(kind, "trigger.manual" | "trigger.chat" | "developer.git" | "agent.run"),
        "inputs": inputs,
        "outputs": outputs,
        "needsRepository": kind == "developer.git",
    });
    if kind == "trigger.manual" {
        handles["repositoryParam"] = json!("repository");
    }
    Some(handles)
}

fn graph(trigger: &Value, nodes: &Value, edges: &Value) -> Value {
    let nodes = nodes.as_array().expect("the nodes are a list");
    let node_handles: Map<String, Value> = std::iter::once(trigger)
        .chain(nodes)
        .filter_map(|node| {
            let id = node["id"].as_str().expect("a node has an id");
            let kind = node["kind"].as_str().expect("a node has a kind");
            handles_of(kind).map(|handles| (id.to_owned(), handles))
        })
        .collect();
    json!({ "trigger": trigger, "nodes": nodes, "edges": edges, "nodeHandles": node_handles })
}

#[cfg(feature = "workflow-check-wasm")]
fn graph_findings(input: &Value) -> Value {
    let found = check_workflow_graph_json(&input.to_string()).expect("the input reads");
    serde_json::from_str(&found).expect("the findings are JSON")
}
