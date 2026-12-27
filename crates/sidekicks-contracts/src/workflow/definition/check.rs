//! The workflow checks as WebAssembly exports for the builder, which runs them in the page while a
//! connection is dragged and before a save, and the condition a param's `showWhen` and a kind's
//! sandbox are read by. The daemon's save runs the same graph and parameter checks, the latter with
//! each node's kind's parameter list. Each takes its arguments as one JSON text, each node's
//! handles among them as data, and answers JSON text; a text that does not read throws. The exports
//! keep their Rust names: the page calls them only through its loader, which reads their JSON.

use std::collections::HashMap;
use std::convert::Infallible;

use jsonata_core::parser::parse;
use wasm_bindgen::JsError;
use wasm_bindgen::prelude::wasm_bindgen;

use crate::wire::record::JsonRecord;
use crate::workflow::definition::content_hash::hash_canonical_json;
use crate::workflow::definition::document::{
    WorkflowExpressionBindings, WorkflowExpressionIndex, WorkflowNode, WorkflowNodeId,
    WorkflowNodeKindId, WorkflowNodeOnError, WorkflowTriggerNode,
};
use crate::workflow::definition::expression_template::bindings::NodeReferences;
use crate::workflow::definition::expression_template::param_strings::walk_param_strings;
use crate::workflow::definition::expression_template::{
    TemplatePart, TemplateText, is_literal_param, read_template,
};
use crate::workflow::definition::layout::{WorkflowDrawing, node_box_size};
use crate::workflow::definition::params::{
    WorkflowConditionCheckInput, WorkflowNodeParamsCheckInput, check_workflow_node_params,
    is_condition_met,
};
use crate::workflow::definition::refusals::{
    WorkflowConnectionCheckInput, WorkflowGraphCheckInput, check_workflow_connection,
    check_workflow_graph,
};
use crate::workflow::definition::versions::{WorkflowVersionNode, run_members};
use crate::workflow::kind::WorkflowNodeKindSpec;

mod fields;

/// Indexes literal node and field references in edited parameters. Incomplete expressions remain
/// editable and are reported by the save check. Fails if the inputs do not read.
#[wasm_bindgen]
pub fn workflow_expression_bindings_json(input: &str) -> Result<String, JsError> {
    type Owner = (
        WorkflowNodeKindId,
        JsonRecord,
        Option<WorkflowExpressionBindings>,
    );
    let (owners, names): (Vec<Owner>, Vec<(String, WorkflowNodeId)>) = serde_json::from_str(input)?;
    let labels = names
        .iter()
        .map(|(label, id)| (label.as_str(), id))
        .collect::<HashMap<_, _>>();
    let bindings = owners
        .into_iter()
        .map(|(kind, params, previous)| {
            let mut references = NodeReferences::default();
            let mut fields = Vec::new();
            let Ok(()) = walk_param_strings(&params, |path, text| {
                if is_literal_param(kind.0.as_str(), &path.param) {
                    return Ok(());
                }
                if let Ok(TemplateText::Expression(template)) = read_template(text) {
                    for part in template.parts() {
                        if let TemplatePart::Expression(expression) = part
                            && let Ok(mut tree) = parse(expression)
                        {
                            let mut sources = HashMap::new();
                            references.bind_and_visit(
                                expression,
                                &mut tree,
                                previous.as_ref(),
                                &labels,
                                |label, id| {
                                    sources.insert(label.to_owned(), id.clone());
                                },
                            );
                            fields::collect(tree, &path.param, &sources, &mut fields);
                        }
                    }
                }
                Ok::<(), Infallible>(())
            });
            WorkflowExpressionIndex {
                bindings: references.into_bindings(),
                fields,
            }
        })
        .collect::<Vec<_>>();
    Ok(serde_json::to_string(&bindings)?)
}

/// Compares two nodes by the partial run's rules, including any declared trigger inputs.
#[wasm_bindgen]
pub fn same_workflow_execution_json(input: &str) -> Result<bool, JsError> {
    let nodes: [WorkflowTriggerNode; 2] = serde_json::from_str(input)?;
    let [before, after] = nodes.map(WorkflowVersionNode::Trigger);
    Ok(run_members(&before) == run_members(&after))
}

/// The content hash a manual run records on a step that returns its pin.
#[wasm_bindgen]
pub fn workflow_pin_hash_json(input: &str) -> Result<String, JsError> {
    let hash = hash_canonical_json(&serde_json::from_str(input)?)?;
    Ok(hash.0.as_str().to_owned())
}

/// The width and height of a node in canvas units.
#[wasm_bindgen]
pub fn workflow_node_box(
    kind_label: &str,
    count_width: f64,
    handles: u32,
    extra_line: bool,
) -> Box<[f64]> {
    Box::new(node_box_size(kind_label, count_width, handles, extra_line))
}

/// Places nodes from their ids, kinds and edges. Throws if the graph cannot be placed.
#[wasm_bindgen]
pub fn layout_workflow_json(input: &str, count_width: Option<f64>) -> Result<String, JsError> {
    let drawing: WorkflowDrawing = serde_json::from_str(input)?;
    Ok(serde_json::to_string(&drawing.layout(count_width)?)?)
}

/// Resolves the configured node's ports from its catalog entry, parameters and error setting.
#[wasm_bindgen]
pub fn workflow_handles_json(input: &str) -> Result<String, JsError> {
    let (spec, params, on_error): (
        WorkflowNodeKindSpec,
        JsonRecord,
        Option<WorkflowNodeOnError>,
    ) = serde_json::from_str(input)?;
    Ok(serde_json::to_string(&spec.handles(&params, on_error))?)
}

/// Runs the graph check over `{trigger?, nodes, edges, nodeHandles}` and answers its findings as a
/// JSON array, empty when the graph is accepted; throws when the input does not read.
#[wasm_bindgen]
pub fn check_workflow_graph_json(input: &str) -> Result<String, JsError> {
    let input: WorkflowGraphCheckInput = serde_json::from_str(input)?;
    let trigger = input.trigger.as_ref().map(WorkflowNode::from);
    let node_handles: HashMap<_, _> = input.node_handles.into_map().into_iter().collect();
    let findings =
        check_workflow_graph(trigger.as_ref(), &input.nodes, &input.edges, &node_handles);
    Ok(serde_json::to_string(&findings)?)
}

/// Runs the connection check over `{trigger?, nodes, edges, edge, nodeHandles}` and answers the
/// findings the connection adds to the document as a JSON array, empty when it is accepted; throws
/// when the input does not read. `edge` carries the id the page will store it under; on a
/// reconnect, `edges` include the edge that the new connection replaces.
#[wasm_bindgen]
pub fn check_workflow_connection_json(input: &str) -> Result<String, JsError> {
    let input: WorkflowConnectionCheckInput = serde_json::from_str(input)?;
    let trigger = input.trigger.as_ref().map(WorkflowNode::from);
    let node_handles: HashMap<_, _> = input.node_handles.into_map().into_iter().collect();
    let findings = check_workflow_connection(
        trigger.as_ref(),
        &input.nodes,
        &input.edges,
        &input.edge,
        &node_handles,
    );
    Ok(serde_json::to_string(&findings)?)
}

/// Checks one node’s parameters and returns the refused values as a JSON array
/// of `{path, message, rule?}`, empty when every value is accepted; throws when the input does not
/// read.
#[wasm_bindgen]
pub fn check_workflow_node_params_json(input: &str) -> Result<String, JsError> {
    let input: WorkflowNodeParamsCheckInput = serde_json::from_str(input)?;
    let issues =
        check_workflow_node_params(input.kind.0.as_str(), &input.params, &input.specs, None);
    Ok(serde_json::to_string(&issues)?)
}

/// Reads the condition over `{condition, params, specs}`: whether each param it names holds one of
/// its listed values, a param's default in `specs` standing in for a value `params` leaves out;
/// throws when the input does not read.
#[wasm_bindgen]
pub fn is_workflow_condition_met_json(input: &str) -> Result<bool, JsError> {
    let input: WorkflowConditionCheckInput = serde_json::from_str(input)?;
    Ok(is_condition_met(
        &input.condition,
        |param_id| input.params.get(param_id),
        &input.specs,
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::is_workflow_condition_met_json;

    #[test]
    fn the_condition_export_uses_the_default_until_the_page_sends_a_value() {
        let mut input = json!({
            "condition": { "mode": ["full"] },
            "params": {},
            "specs": [{
                "id": "mode",
                "label": "Mode",
                "type": "select",
                "options": [
                    { "value": "full", "label": "Full" },
                    { "value": "quick", "label": "Quick" },
                ],
                "default": "full",
            }],
        });
        assert!(is_workflow_condition_met_json(&input.to_string()).expect("the input reads"));
        input["params"]["mode"] = json!("quick");
        assert!(!is_workflow_condition_met_json(&input.to_string()).expect("the input reads"));
    }
}
