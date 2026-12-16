//! One explicitly saved file per item, included when the run posts its results.

use serde_json::json;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;

use super::{NodeKind, attach, failed, item_kind, publish, rendered, text};
use crate::engine::ports::artifacts::{ArtifactSource, StepArtifact};

/// The output step that saves Markdown, JSON or the item's binary attachment.
pub(super) fn kind() -> NodeKind {
    item_kind(
        "output.saveArtifact",
        "Save a file with the run’s results.",
        "file",
        json!([
            {"id":"name","type":"string","label":"Name","required":true},
            {"id":"kind","type":"select","label":"Kind","default":"markdown","options":[
                {"value":"markdown","label":"Markdown"},
                {"value":"json","label":"JSON"},
                {"value":"binary","label":"Binary"}
            ]}
        ]),
        WorkflowNodeSideEffects::Local,
        |context, params, mut item| {
            Box::pin(async move {
                let name = text(params, "name", "")?.trim();
                if name.is_empty() {
                    return Err(failed("A file name is required."));
                }
                let json = &item.json.0;
                let (media_type, source) = match text(params, "kind", "markdown")? {
                    "markdown" => {
                        let body = json
                            .get("text")
                            .or_else(|| json.get("markdown"))
                            .unwrap_or(json);
                        (
                            "text/markdown",
                            ArtifactSource::Bytes(rendered(body).into_bytes()),
                        )
                    }
                    "json" => (
                        "application/json",
                        ArtifactSource::Bytes(serde_json::to_vec(json).map_err(failed)?),
                    ),
                    "binary" => {
                        let files = item
                            .binary
                            .as_ref()
                            .map(sidekicks_contracts::wire::record::Record::as_map);
                        let file = files
                            .and_then(|files| {
                                if files.len() == 1 {
                                    files.values().next()
                                } else {
                                    files.get("data")
                                }
                            })
                            .ok_or_else(|| {
                                failed("Choose one attachment or put it in the data field.")
                            })?;
                        (
                            file.mime_type.as_str(),
                            ArtifactSource::Stored(file.artifact_id),
                        )
                    }
                    unknown => return Err(failed(format!("Unknown artifact kind {unknown}."))),
                };
                let output = StepArtifact {
                    name: name.to_owned(),
                    media_type: media_type.to_owned(),
                    saved: true,
                    source,
                };
                attach(
                    &mut item,
                    "data".to_owned(),
                    publish(context, output).await?,
                );
                Ok(vec![item])
            })
        },
    )
}
