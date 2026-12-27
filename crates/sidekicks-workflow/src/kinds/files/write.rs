//! One approved path and one atomic replacement per item. The opened parent directory
//! stays pinned during the copy, including when it takes several reads of a large artifact.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::workflow::definition::item::{WorkflowBinaryRef, WorkflowItem};
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use sidekicks_platforms::wsl::{DriveMounts, WslStream};
use sidekicks_platforms::{
    RegularFileChange, ReplacementMode, real_path, replace_regular_file_while,
};
use sidekicks_std::file::real_location::{resolve_real_location, resolve_real_path};
use tokio::io::AsyncWriteExt as _;
use tokio_util::sync::CancellationToken;

use super::{
    Items, NodeKind, Parameters, StepContext, StepFailure, check_running, failed, item_kind, path,
    read_source, rendered,
};
use crate::engine::files::{EditTarget, GuestEdit};
use crate::engine::ports::artifacts::ArtifactStream;
use crate::runs::step_action::StepAction;
use crate::wsl::{self, Request};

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
    let mut guest = wsl::open(context, Request::Write).await.map_err(failed)?;
    let (destination, guest_edit) = if let Some(stream) = &mut guest {
        stream
            .reply(&(&context.working_folder, requested))
            .await
            .map_err(failed)?;
        stream.read_reply().await.map_err(failed)?
    } else {
        let destination = Destination::resolve(&context.working_folder, requested)
            .await
            .map_err(failed)?;
        (destination, None)
    };
    context
        .approve(StepAction::FileWrite {
            target: destination.target.clone(),
            is_inside: destination.is_inside,
            changes_git: destination.changes_git,
        })
        .await?;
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
    let target = destination.target.clone();
    let edit = EditTarget {
        path: target.clone(),
        guest: guest_edit,
    };
    let finish;
    let result = if let Some(mut stream) = guest.take() {
        tokio::select! {
            () = context.cancel.cancelled() => return Err(failed("The write was canceled.")),
            result = send(&mut stream, contents) => result.map_err(failed)?,
        }
        check_running(context)?;
        // EOF commits this transfer. A lost reply may follow a successful replacement.
        finish = context.begin_file_write(edit);
        stream.shutdown().await.map_err(failed)?;
        stream
            .read_reply::<Result<(), String>>()
            .await
            .map_err(failed)?
            .map_err(failed)
    } else {
        finish = context.begin_file_write(edit);
        destination
            .write(contents, context.cancel.clone())
            .await
            .map_err(failed)
    };
    finish(result.is_ok());
    result?;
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

#[derive(serde::Serialize, serde::Deserialize)]
struct Destination {
    checkout: PathBuf,
    target: PathBuf,
    is_inside: bool,
    changes_git: bool,
}

impl Destination {
    async fn resolve(working: &Path, requested: &Path) -> io::Result<Self> {
        let checkout = resolve_real_path(working).await?;
        let target = resolve_real_location(&checkout.join(requested)).await?;
        let git = resolve_real_location(&checkout.join(".git")).await?;
        Ok(Self {
            is_inside: target.starts_with(&checkout),
            changes_git: target.starts_with(git.join("hooks"))
                || target.starts_with(git.join("config")),
            target,
            checkout,
        })
    }

    async fn write(self, contents: Contents, cancel: CancellationToken) -> io::Result<()> {
        // The blocking copy may outlive the task awaiting it, including on a guest
        // stream reset. Cancel only this copy when that task goes away.
        let cancel = cancel.child_token();
        let _cancel_on_drop = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            replace(&self.checkout, &self.target, contents, &cancel)
        })
        .await
        .map_err(io::Error::other)?
    }
}

async fn send(stream: &mut WslStream, contents: Contents) -> io::Result<()> {
    match contents {
        Contents::Text(text) => {
            stream.reply(&text.len()).await?;
            stream.write_all(text.as_bytes()).await?;
        }
        Contents::Attachment(mut source) => {
            stream.reply(&source.size).await?;
            if tokio::io::copy(&mut source.reader, stream).await? != source.size {
                return Err(io::Error::other("The attachment changed during the write."));
            }
        }
    }
    Ok(())
}

/// Resolves the canonical paths here, and pins the approved destination during the copy.
pub(crate) async fn serve(mut stream: WslStream) -> io::Result<()> {
    let (folder, requested): (PathBuf, PathBuf) = stream.read_reply().await?;
    let destination = Destination::resolve(&folder, &requested).await?;
    // Include only this file's alias in the existing admission reply. A missing
    // mount table must not prevent the approved write.
    let guest_edit = tokio::task::spawn_blocking(DriveMounts::read)
        .await
        .map_err(io::Error::other)
        .and_then(|mounts| mounts)
        .inspect_err(|error| tracing::warn!(%error, "could not read the edit's mounted drives"))
        .ok()
        .map(|mounts| GuestEdit::resolve(&mounts, &destination.target));
    stream.reply(&(&destination, guest_edit)).await?;
    let size = stream.read_reply().await?;
    let (reader, mut writer) = stream.split();
    let source = ArtifactStream {
        size,
        reader: Box::new(reader),
    };
    let result = destination
        .write(Contents::Attachment(source), CancellationToken::new())
        .await;
    writer
        .reply(&result.map_err(|error| error.to_string()))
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
    let check_cancellation = || {
        if cancel.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "The write was canceled.",
            ));
        }
        Ok(())
    };
    check_cancellation()?;
    let check = || {
        check_cancellation()?;
        let actual = real_path(parent)?;
        if actual != parent || (inside && !actual.starts_with(checkout)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The destination folder changed after approval.",
            ));
        }
        Ok(())
    };
    let replaced = replace_regular_file_while(
        root,
        relative,
        ReplacementMode::Create(0o644),
        |file| {
            check()?;
            match contents {
                Contents::Text(text) => file.write_all(text.as_bytes())?,
                Contents::Attachment(stream) => {
                    io::copy(&mut read_source(stream, cancel.clone()), file)?;
                }
            }
            Ok(())
        },
        || {
            check()?;
            Ok(RegularFileChange::Replace)
        },
    )?;
    if !replaced {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    Ok(())
}
