//! One approved path and one atomic replacement per item. The opened parent directory
//! stays pinned during the copy, including when it takes several reads of a large artifact.

use std::io::{self, Write as _};
use std::path::Path;

use serde_json::{Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::workflow::definition::item::{WorkflowBinaryRef, WorkflowItem};
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use sidekicks_platforms::{ReplacementMode, real_path, replace_regular_file};
use sidekicks_std::file::real_location::{resolve_real_location, resolve_real_path};
use tokio_util::sync::CancellationToken;

use super::{
    Items, NodeKind, Parameters, StepContext, StepFailure, check_running, failed, item_kind, path,
    read_source, rendered,
};
use crate::engine::ports::artifacts::ArtifactStream;
use crate::runs::step_action::StepAction;

/// A write of the evaluated body or a binary item field, subject to the run's level.
pub(super) fn kind() -> NodeKind {
    item_kind(
        "files.write",
        "Write one file per item.",
        "file",
        json!([
            {"id":"path","type":"path","label":"Path","required":true},
            {"id":"body","type":"text","label":"Body","help":"Required unless writing a binary field."},
            {"id":"binary","type":"string","label":"Binary","help":"The attachment field to write in place of Body."}
        ]),
        WorkflowNodeSideEffects::Local,
        |context, params, item| Box::pin(write(context, params, item)),
    )
}

enum Contents {
    Text(String),
    Attachment(ArtifactStream),
}

async fn write(context: &StepContext, params: &Parameters, mut item: WorkflowItem) -> Items {
    let requested = path(params)?;
    if requested.file_name().is_none() {
        return Err(failed("Choose a file to write."));
    }
    let checkout = resolve_real_path(&context.working_folder)
        .await
        .map_err(failed)?;
    let target = resolve_real_location(&checkout.join(requested))
        .await
        .map_err(failed)?;
    approve(context, &checkout, &target).await?;
    check_running(context)?;

    let contents = if let Some(source) = params
        .get("binary")
        .filter(|value| value.as_str() != Some(""))
    {
        let artifact = attachment(&item, source)?;
        let stream = context
            .payloads
            .open(context.session_id, artifact)
            .await
            .map_err(failed)?;
        Contents::Attachment(stream)
    } else {
        let body = params
            .get("body")
            .ok_or_else(|| failed("A body or binary field is required."))?;
        Contents::Text(rendered(body))
    };
    let cancel = context.cancel.clone();
    let destination = target.clone();
    tokio::task::spawn_blocking(move || replace(&checkout, &destination, contents, &cancel))
        .await
        .map_err(failed)?
        .map_err(failed)?;
    context.record_file_write(&target);
    if !item.json.0.is_object() {
        item.json.0 = json!({"data": item.json.0.take()});
    }
    item.json.0["path"] = Value::String(target.to_string_lossy().into_owned());
    Ok(vec![item])
}

fn attachment(item: &WorkflowItem, source: &Value) -> Result<ArtifactId, StepFailure> {
    if let Value::String(field) = source {
        return item
            .binary
            .as_ref()
            .and_then(|files| files.as_map().get(field))
            .map(|file| file.artifact_id)
            .ok_or_else(|| failed(format!("No attachment in {field}.")));
    }
    serde_json::from_value::<WorkflowBinaryRef>(source.clone())
        .map(|file| file.artifact_id)
        .map_err(failed)
}

async fn approve(context: &StepContext, checkout: &Path, target: &Path) -> Result<(), StepFailure> {
    let git_folder = resolve_real_location(&checkout.join(".git"))
        .await
        .map_err(failed)?;
    context
        .approve(StepAction::FileWrite {
            target: target.to_owned(),
            checkout_root: checkout.to_owned(),
            git_folder,
        })
        .await
}

fn replace(
    checkout: &Path,
    target: &Path,
    contents: Contents,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let inside = target.starts_with(checkout);
    let root = target
        .ancestors()
        .last()
        .ok_or(io::ErrorKind::InvalidInput)?;
    let relative = target.strip_prefix(root).map_err(io::Error::other)?;
    let check = || {
        if cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The write was canceled.",
            ));
        }
        let actual = real_path(parent)?;
        if actual != parent || (inside && !actual.starts_with(checkout)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The destination folder changed after approval.",
            ));
        }
        Ok(())
    };
    replace_regular_file(root, relative, ReplacementMode::Create(0o644), |file| {
        check()?;
        match contents {
            Contents::Text(text) => file.write_all(text.as_bytes())?,
            Contents::Attachment(stream) => {
                io::copy(&mut read_source(stream, cancel.clone()), file)?;
            }
        }
        check()
    })
}
