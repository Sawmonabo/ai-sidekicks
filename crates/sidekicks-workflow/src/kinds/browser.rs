//! Browser steps act on the run's single session page. The engine resolves expressions per item.

use serde_json::{Map, Value, json};
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;

use super::items::{attach, data_item, failed, item_kind, publish, text};
use super::{NodeKind, StepContext, StepFailure};
use crate::engine::ports::PortError;
use crate::engine::ports::artifacts::{ArtifactSource, StepArtifact};
use crate::engine::ports::browser::PageAction;

/// The workflow catalog's four browser operations.
pub(super) fn kinds() -> [NodeKind; 4] {
    let selector = json!({"id":"selector","label":"Selector","type":"string","required":true});
    [
        item_kind(
            "browser.open",
            "Open a URL in Preview.",
            "globe",
            json!([
                {"id":"url","type":"string","label":"URL","required":true},
                {"id":"waitFor","type":"string","label":"Wait for","default":"load",
                 "help":"Enter load, domcontentloaded, networkidle, or a CSS selector."}
            ]),
            WorkflowNodeSideEffects::External,
            |context, params, item| {
                Box::pin(async move {
                    let url = text(params, "url", "")?;
                    let wait_for = text(params, "waitFor", "load")?;
                    run(context, context.page.open(url, wait_for)).await?;
                    Ok(vec![item])
                })
            },
        ),
        item_kind(
            "browser.extract",
            "Read one item for each matching element.",
            "list",
            json!([
                selector,{"id":"fields","type":"json","label":"Fields",
                    "help":"Map a field to a CSS selector or to an object with selector and attribute."}
            ]),
            WorkflowNodeSideEffects::None,
            |context, params, _| {
                Box::pin(async move {
                    let empty = Map::new();
                    let fields = match params.get("fields") {
                        None => &empty,
                        Some(Value::Object(fields)) => fields,
                        Some(_) => return Err(failed("Fields must be a JSON object.")),
                    };
                    let selector = text(params, "selector", "")?;
                    let rows = run(context, context.page.extract(selector, fields)).await?;
                    Ok(rows.into_iter().map(data_item).collect())
                })
            },
        ),
        item_kind(
            "browser.screenshot",
            "Save a PNG of the current page.",
            "camera",
            json!([
                {"id":"fullPage","type":"boolean","label":"Full page","default":true}
            ]),
            WorkflowNodeSideEffects::Local,
            |context, params, mut item| {
                Box::pin(async move {
                    let full_page = match params.get("fullPage") {
                        None => true,
                        Some(Value::Bool(value)) => *value,
                        Some(_) => return Err(failed("Full page must be on or off.")),
                    };
                    let bytes = run(context, context.page.screenshot(full_page)).await?;
                    let output = StepArtifact {
                        name: "screenshot.png".to_owned(),
                        media_type: "image/png".to_owned(),
                        source: ArtifactSource::Bytes(bytes),
                        saved: false,
                    };
                    attach(
                        &mut item,
                        "data".to_owned(),
                        publish(context, output).await?,
                    );
                    Ok(vec![item])
                })
            },
        ),
        item_kind(
            "browser.act",
            "Click, type or submit on the current page.",
            "mouse-pointer",
            json!([
                {"id":"action","label":"Action","type":"select","default":"click","options":[
                    {"label":"Click","value":"click"},{"label":"Type","value":"type"},{"label":"Submit","value":"submit"}
                ]},
                selector,{"id":"text","label":"Text","type":"string","showWhen":{"action":["type"]}}
            ]),
            WorkflowNodeSideEffects::External,
            |context, params, item| {
                Box::pin(async move {
                    let action = match text(params, "action", "click")? {
                        "click" => PageAction::Click,
                        "type" => PageAction::Type(text(params, "text", "")?),
                        "submit" => PageAction::Submit,
                        _ => return Err(failed("Choose Click, Type, or Submit.")),
                    };
                    run(
                        context,
                        context.page.act(text(params, "selector", "")?, action),
                    )
                    .await?;
                    Ok(vec![item])
                })
            },
        ),
    ]
}

async fn run<T>(
    context: &StepContext,
    call: impl Future<Output = Result<T, PortError>>,
) -> Result<T, StepFailure> {
    context
        .cancel
        .run_until_cancelled(call)
        .await
        .ok_or_else(|| failed("The step was canceled."))?
        .map_err(failed)
}
