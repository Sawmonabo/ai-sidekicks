//! Render the evaluated template into a new text item.

use serde_json::json;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;

use super::{NodeKind, data_item, failed, item_kind, rendered};

/// A multiline template whose expressions the engine evaluates against the current item.
pub(super) fn kind() -> NodeKind {
    item_kind(
        "files.template",
        "Render one string per item.",
        "text",
        json!([{"id":"template","type":"text","label":"Template","required":true}]),
        WorkflowNodeSideEffects::None,
        |_, params, _| {
            Box::pin(async move {
                let template = params
                    .get("template")
                    .ok_or_else(|| failed("A template is required."))?;
                Ok(vec![data_item(json!({"text": rendered(template)}))])
            })
        },
    )
}
