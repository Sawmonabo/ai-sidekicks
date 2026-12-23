//! Flow nodes share the graph's port counts and the engine's per-item and error routing.

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{WorkflowMergeMode, WorkflowNode};
use sidekicks_contracts::workflow::definition::handle::{
    DEFAULT_FLOW_BRANCHES, merge_inputs, switch_outputs, switch_rule_count,
};
use sidekicks_contracts::workflow::definition::item::{WorkflowItem, WorkflowPairedItem};
use sidekicks_contracts::workflow::kind::WORKFLOW_NODE_KIND_NAMES;

use super::step_context::StepContext;
use super::{NodeExecutor, NodeKind, StepFailure, StepOutcome, uncoded_step_error};

pub(crate) mod loop_items;
mod merge;
mod set_vars;
pub(crate) mod wait;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    If,
    Switch,
    LoopItems,
    Merge,
    SetVars,
    Wait,
    StopError,
}

/// Each flow kind contributes its fields and ports to the same catalog the editor reads.
pub(super) fn kinds() -> [NodeKind; 7] {
    [
        Flow::If,
        Flow::Switch,
        Flow::LoopItems,
        Flow::Merge,
        Flow::SetVars,
        Flow::Wait,
        Flow::StopError,
    ]
    .map(Flow::kind)
}

impl Flow {
    fn kind(self) -> NodeKind {
        let (id, icon, description, params) = match self {
            Self::If => (
                "flow.if",
                "git-branch",
                "Send each item to the true or false branch.",
                json!([
                    {"id":"left","type":"expression","label":"Left","required":true},
                    {"id":"operator","type":"select","label":"Operator","default":"equals","options":[
                        {"value":"equals","label":"Equals"},{"value":"notEquals","label":"Does not equal"},
                        {"value":"contains","label":"Contains"},{"value":"greaterThan","label":"Greater than"}
                    ]},
                    {"id":"right","type":"expression","label":"Right","required":true}
                ]),
            ),
            Self::Switch => (
                "flow.switch",
                "split",
                "Route by a field or expression giving a rule number starting at 1. Other values go to Fallback.",
                json!([
                    {"id":"field","type":"expression","label":"Field","required":true},
                    {"id":"rules","type":"number","label":"Rules","default":DEFAULT_FLOW_BRANCHES,
                     "help":"The output set is derived from this count and re-registers on write."}
                ]),
            ),
            Self::LoopItems => (
                "flow.loopItems",
                "repeat",
                "Send batches through the loop and collect the returned items.",
                json!([
                    {"id":"batchSize","type":"number","label":"Batch size","required":true,"default":1},
                    {"id":"reset","type":"boolean","label":"Reset between runs","default":false,
                     "help":"Start a new batch sequence each time items enter this step."}
                ]),
            ),
            Self::Merge => (
                "flow.merge",
                "merge",
                "Join items from numbered inputs.",
                merge::params(),
            ),
            Self::SetVars => (
                "flow.setVars",
                "variable",
                "Set item fields and variables for later steps.",
                set_vars::params(),
            ),
            Self::Wait => (
                "flow.wait",
                "clock",
                "Pause until a duration passes or an instant arrives.",
                wait::params(),
            ),
            Self::StopError => (
                "flow.stopError",
                "octagon-x",
                "End the run with this error.",
                json!([
                    {"id":"message","type":"text","label":"Message","required":true}
                ]),
            ),
        };
        let (_, display_name) = WORKFLOW_NODE_KIND_NAMES
            .iter()
            .find(|(kind, _)| *kind == id)
            .expect("each built-in has a name");
        let inputs = if self == Self::Merge {
            json!(merge_inputs(DEFAULT_FLOW_BRANCHES))
        } else {
            json!([{"id":"inputs/main/0","type":"main","label":"In"}])
        };
        let outputs = match self {
            Self::If => two_outputs("true", "false"),
            Self::LoopItems => two_outputs("done", "loop"),
            Self::Switch => json!(switch_outputs(DEFAULT_FLOW_BRANCHES)),
            Self::StopError => json!([]),
            Self::Merge | Self::SetVars | Self::Wait => {
                json!([{"id":"outputs/main/0","type":"main","label":"Out"}])
            }
        };
        let side_effects = if self == Self::SetVars {
            "local"
        } else {
            "none"
        };
        let mut spec = json!({
            "kind": id, "version": 1, "category": "flow", "displayName": display_name,
            "icon": icon, "description": description, "params": params,
            "inputs": inputs, "outputs": outputs,
            "inputsDeriveFromParams": self == Self::Merge,
            "outputsDeriveFromParams": self == Self::Switch,
            "capabilities": {
                "cancelable": true, "resumable": true,
                "sideEffects": side_effects, "repository": false
            }
        });
        if matches!(self, Self::If | Self::Switch | Self::SetVars) {
            spec["perItem"] = json!({});
        }
        NodeKind {
            spec: serde_json::from_value(spec).expect("each flow kind declares its parameters"),
            loop_output: (self == Self::LoopItems).then_some(1),
            shell_line_param: None,
            executor: Box::new(self),
        }
    }
}

fn two_outputs(first: &str, second: &str) -> Value {
    json!([
        {"id":"outputs/main/0","type":"main","label":first},
        {"id":"outputs/main/1","type":"main","label":second}
    ])
}

impl NodeExecutor for Flow {
    fn readies_on_first_input(&self, node: &WorkflowNode) -> bool {
        *self == Self::Merge
            && node.params.as_map().get("mode").is_some_and(|mode| {
                matches!(
                    WorkflowMergeMode::deserialize(&mode.0),
                    Ok(WorkflowMergeMode::FirstToArrive)
                )
            })
    }

    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context
                .item_params(0)
                .await
                .map_err(|error| fail(error.to_string()))?;
            match self {
                Self::Merge => merge::join(context, &params, inputs),
                Self::LoopItems => loop_items::batch(context, &params, inputs),
                Self::Wait => wait::until(&params, inputs),
                Self::StopError => {
                    let message = text(&params, "message")?;
                    Err(StepFailure::EndsRun(Box::new(uncoded_step_error(
                        message.to_owned(),
                    ))))
                }
                Self::If | Self::Switch | Self::SetVars => {
                    let mut item = inputs
                        .into_iter()
                        .flatten()
                        .next()
                        .expect("a per-item call gets one item");
                    item.paired_item = None;
                    let (count, index) = match self {
                        Self::If => (2, usize::from(!compare(&params)?)),
                        Self::Switch => {
                            let count =
                                switch_rule_count(context.graph_param("rules")).map_err(fail)?;
                            let field = required(&params, "field")?;
                            let value = field
                                .as_str()
                                .and_then(|name| item.json.0.get(name))
                                .unwrap_or(field);
                            let index = value
                                .as_u64()
                                .or_else(|| value.as_str()?.parse().ok())
                                .and_then(|rule| usize::try_from(rule).ok())
                                .filter(|rule| (1..=count).contains(rule))
                                .map_or(count, |rule| rule - 1);
                            (count + 1, index)
                        }
                        Self::SetVars => {
                            set_vars::assign(context, &params, &mut item)?;
                            (1, 0)
                        }
                        Self::Merge | Self::LoopItems | Self::Wait | Self::StopError => {
                            unreachable!("only per-item kinds use a single item")
                        }
                    };
                    let mut outputs = vec![Vec::new(); count];
                    outputs[index].push(item);
                    Ok(StepOutcome::Outputs(outputs))
                }
            }
        })
    }
}

fn compare(params: &Map<String, Value>) -> Result<bool, StepFailure> {
    let left = required(params, "left")?;
    let right = required(params, "right")?;
    match params.get("operator").map_or(Some("equals"), Value::as_str) {
        Some("equals") => Ok(left == right),
        Some("notEquals") => Ok(left != right),
        Some("contains") => match (left, right) {
            (Value::String(text), Value::String(needle)) => Ok(text.contains(needle)),
            (Value::Array(values), value) => Ok(values.contains(value)),
            _ => Err(fail("Contains needs two strings or an array and a value.")),
        },
        Some("greaterThan") => match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => Ok(left > right),
            _ => Err(fail("Greater than needs two numbers.")),
        },
        _ => Err(fail("Choose a comparison operator.")),
    }
}

fn required<'a>(params: &'a Map<String, Value>, name: &str) -> Result<&'a Value, StepFailure> {
    params
        .get(name)
        .ok_or_else(|| fail(format!("Missing {name}.")))
}

fn text<'a>(params: &'a Map<String, Value>, name: &str) -> Result<&'a str, StepFailure> {
    required(params, name)?
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| fail(format!("{name} needs nonempty text.")))
}

fn paired(item: usize, input: Option<usize>) -> WorkflowPairedItem {
    WorkflowPairedItem {
        item: SafeInt::from_usize(item),
        input: input.map(SafeInt::from_usize),
    }
}

fn fail(message: impl Into<String>) -> StepFailure {
    StepFailure::Failed(Box::new(uncoded_step_error(message.into())))
}
