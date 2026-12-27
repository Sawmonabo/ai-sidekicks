//! Steps that process one input item at a time use the engine's ordered error and lineage rules.

use std::fmt::Display;

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::workflow::definition::item::{WorkflowBinaryRef, WorkflowItem};
use sidekicks_contracts::workflow::kind::{
    WORKFLOW_NODE_KIND_NAMES, WorkflowNodeKindSpec, WorkflowNodeSideEffects,
};

use super::{NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome, uncoded_step_error};
use crate::engine::ports::artifacts::StepArtifact;

/// The parameters evaluated for one input item.
pub(super) type Parameters = Map<String, Value>;
/// The outputs produced for one input.
pub(super) type Items = Result<Vec<WorkflowItem>, StepFailure>;
type Execute =
    for<'step> fn(&'step StepContext, &'step Parameters, WorkflowItem) -> BoxFuture<'step, Items>;

struct ItemStep(Execute);

/// A per-item kind with a single main input and output.
pub(super) fn item_kind(
    kind: &str,
    description: &str,
    icon: &str,
    params: Value,
    effects: WorkflowNodeSideEffects,
    execute: Execute,
) -> NodeKind {
    NodeKind {
        spec: item_spec(kind, description, icon, params, effects),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(ItemStep(execute)),
    }
}

/// A single main input and output with per-item execution, including custom executors.
pub(super) fn item_spec(
    kind: &str,
    description: &str,
    icon: &str,
    params: Value,
    effects: WorkflowNodeSideEffects,
) -> WorkflowNodeKindSpec {
    let (_, name) = WORKFLOW_NODE_KIND_NAMES
        .iter()
        .find(|(id, _)| *id == kind)
        .expect("each shipped kind has a catalog name");
    let (category, _) = kind.split_once('.').expect("a kind has a category");
    let mut spec = json!({
        "kind": kind, "version": 1, "category": category, "displayName": name,
        "description": description, "icon": icon,
        "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
        "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
        "outputsDeriveFromParams": false, "perItem": {},
        "capabilities": {
            "cancelable": true, "resumable": false, "sideEffects": effects,
            "repository": false
        }
    });
    spec["params"] = params;
    serde_json::from_value(spec).expect("the per-item step's spec reads")
}

impl NodeExecutor for ItemStep {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let mut output = Vec::new();
            for (index, mut item) in inputs.into_iter().flatten().enumerate() {
                check_running(context)?;
                item.paired_item = None;
                let params = context
                    .item_params(index)
                    .await
                    .map_err(|error| failed(error).before_tool_receipt(context.recovering_tool))?;
                output.extend((self.0)(context, &params, item).await?);
                context.mark_progress();
            }
            Ok(StepOutcome::Outputs(vec![output]))
        })
    }
}

/// A failure routed by the node’s error setting.
pub(super) fn failed(reason: impl Display) -> StepFailure {
    StepFailure::Failed(Box::new(uncoded_step_error(reason.to_string())))
}

/// Checks cancellation between units of work.
pub(super) fn check_running(context: &StepContext) -> Result<(), StepFailure> {
    if context.cancel.is_cancelled() {
        return Err(failed("The step was canceled."));
    }
    Ok(())
}

/// Reads a text parameter, using its default only when absent.
pub(super) fn text<'a>(
    params: &'a Parameters,
    key: &str,
    default: &'a str,
) -> Result<&'a str, StepFailure> {
    match params.get(key) {
        Some(Value::String(value)) => Ok(value),
        None => Ok(default),
        Some(_) => Err(failed(format!("The {key} must be text."))),
    }
}

/// A new item with the call’s automatic lineage.
pub(super) fn data_item(value: Value) -> WorkflowItem {
    WorkflowItem {
        json: AnyValue(value),
        binary: None,
        paired_item: None,
        error: None,
    }
}

/// Adds a stored attachment to the item under a data field.
pub(super) fn attach(item: &mut WorkflowItem, field: String, file: WorkflowBinaryRef) {
    let mut files = item.binary.take().unwrap_or_default().into_map();
    files.insert(field, file);
    item.binary =
        Some(Record::new(files).expect("a literal data key or an existing attachment key"));
}

/// Publishes an artifact in the step’s session and records progress.
pub(super) async fn publish(
    context: &StepContext,
    output: StepArtifact,
) -> Result<WorkflowBinaryRef, StepFailure> {
    check_running(context)?;
    let result = context
        .payloads
        .publish(context.session_id, &context.step, output)
        .await
        .map_err(failed)?;
    context.mark_progress();
    Ok(result)
}
