//! Ingest every attachment under its existing field name, or the item itself as JSON.

use serde_json::json;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;

use super::{NodeKind, attach, failed, item_kind, publish, text};
use crate::engine::ports::artifacts::{ArtifactSource, StepArtifact};

/// A middle step whose results travel on the item without being posted to chat.
pub(super) fn kind() -> NodeKind {
    item_kind(
        "files.ingestArtifacts",
        "Publish the item or its attachments and pass their references on.",
        "paperclip",
        json!([{"id":"label","type":"string","label":"Label"}]),
        WorkflowNodeSideEffects::Local,
        |context, params, mut item| {
            Box::pin(async move {
                let label = text(params, "label", "")?.trim();
                let attachments = item.binary.take().unwrap_or_default().into_map();
                if attachments.is_empty() {
                    let output = StepArtifact {
                        name: if label.is_empty() { "data.json" } else { label }.to_owned(),
                        media_type: "application/json".to_owned(),
                        saved: false,
                        source: ArtifactSource::Bytes(
                            serde_json::to_vec(&item.json.0).map_err(failed)?,
                        ),
                    };
                    attach(
                        &mut item,
                        "data".to_owned(),
                        publish(context, output).await?,
                    );
                } else {
                    for (field, file) in attachments {
                        let output = StepArtifact {
                            name: if label.is_empty() {
                                file.file_name.into_string()
                            } else {
                                label.to_owned()
                            },
                            media_type: file.mime_type.into_string(),
                            saved: false,
                            source: ArtifactSource::Stored(file.artifact_id),
                        };
                        attach(&mut item, field, publish(context, output).await?);
                    }
                }
                Ok(vec![item])
            })
        },
    )
}
