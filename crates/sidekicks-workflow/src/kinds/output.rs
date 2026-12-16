//! Output messages belong to the step's completion. The executor prepares them once per
//! execution, so a canceled or failed step leaves no notice or summary behind.

use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::{NOTIFY_NOTICE_MAX_LEN, notify_notice};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::{NOTIFY_KIND, WORKFLOW_NODE_KIND_NAMES};
use sidekicks_contracts::workflow::run::step::events::WorkflowStepPublication;

use super::items::{failed, text};
use super::{NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome};

enum Output {
    Notify,
    WriteSummary,
}

/// The two kinds that publish a message about the run.
pub(super) fn kinds() -> [NodeKind; 2] {
    [Output::Notify, Output::WriteSummary].map(Output::kind)
}

impl Output {
    fn kind(self) -> NodeKind {
        let (id, icon, description, params) = match self {
            Self::Notify => (
                NOTIFY_KIND,
                "bell",
                "Post a notification that opens this run.",
                json!([
                    {"id":"title","type":"string","label":"Title","required":true},
                    {"id":"body","type":"text","label":"Body"}
                ]),
            ),
            Self::WriteSummary => (
                "output.writeSummary",
                "text",
                "Write a summary line for this run.",
                json!([{"id":"text","type":"string","label":"Text","required":true}]),
            ),
        };
        let (_, name) = WORKFLOW_NODE_KIND_NAMES
            .iter()
            .find(|(kind, _)| *kind == id)
            .expect("each output kind has a catalog name");
        NodeKind {
            spec: serde_json::from_value(json!({
                "kind": id, "version": 1, "category": "output", "displayName": name,
                "description": description, "icon": icon, "params": params,
                "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
                "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
                "outputsDeriveFromParams": false,
                "capabilities": {
                    "cancelable": true, "resumable": true, "sideEffects": "local",
                    "repository": false
                }
            }))
            .expect("the output step's spec reads"),
            shell_line_param: None,
            loop_output: None,
            executor: Box::new(self),
        }
    }
}

impl NodeExecutor for Output {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        mut inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context.item_params(0).await.map_err(failed)?;
            let line = |key| {
                // Scrub before flattening multiline values and again after joining the lines.
                let raw = context.redaction.scrub(text(&params, key, "")?);
                let line = raw
                    .trim()
                    .replace(['\r', '\n', '\u{2028}', '\u{2029}'], " ");
                Ok::<_, StepFailure>(context.redaction.scrub(&line).into_owned())
            };
            let publication = match self {
                Self::Notify => {
                    let title = line("title")?;
                    let body = context.redaction.scrub(text(&params, "body", "")?);
                    if title.is_empty() {
                        return Err(failed("A notification title is required."));
                    }
                    let notice = notify_notice(&title, &body).ok_or_else(|| {
                        failed(format!(
                            "A notification can have up to {NOTIFY_NOTICE_MAX_LEN} characters."
                        ))
                    })?;
                    WorkflowStepPublication::Notify { notice }
                }
                Self::WriteSummary => {
                    let text = NonEmptyText::new(line("text")?)
                        .ok_or_else(|| failed("Summary text is required."))?;
                    WorkflowStepPublication::Summary { text }
                }
            };
            for item in inputs.iter_mut().flatten() {
                item.paired_item = None;
            }
            Ok(StepOutcome::Publication {
                outputs: inputs,
                publication,
            })
        })
    }
}
