//! Enumerate matching files off the executor, passing at most one pending batch of paths.
//! The opened file, never its contents, crosses into the publishing service.

use std::path::{Path, PathBuf};

use serde_json::json;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::kind::WorkflowNodeSideEffects;
use sidekicks_platforms::{RegularFileOpen, open_regular_file};
use sidekicks_std::file::real_location::resolve_real_path;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

use super::{
    Items, NodeKind, Parameters, StepContext, StepFailure, attach, check_running, data_item,
    failed, item_kind, path, publish, text,
};
use crate::engine::ports::artifacts::{ArtifactSource, StepArtifact};
use crate::globs::{BATCH, Patterns, glob_path, matches};

/// One file per output item, as a checked text or binary attachment.
pub(super) fn kind() -> NodeKind {
    item_kind(
        "files.read",
        "Read matching files into one item each.",
        "folder",
        json!([
            {"id":"path","type":"path","label":"Path","required":true},
            {"id":"globs","type":"glob","label":"Globs","default":"**/*"},
            {"id":"encoding","type":"select","label":"Encoding","default":"utf8","options":[
                {"value":"utf8","label":"UTF-8"},
                {"value":"binary","label":"Binary"}
            ]}
        ]),
        WorkflowNodeSideEffects::None,
        |context, params, _| Box::pin(read(context, params)),
    )
}

async fn read(context: &StepContext, params: &Parameters) -> Items {
    let requested = path(params)?;
    let patterns = Patterns::list(
        params
            .get("globs")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(failed)?,
        "**/*",
    );
    if patterns.is_empty() {
        return Err(failed("Choose at least one file pattern."));
    }
    let media_type = match text(params, "encoding", "utf8")? {
        "utf8" => "text/plain; charset=utf-8",
        "binary" => "application/octet-stream",
        other => return Err(failed(format!("Unknown file encoding {other}."))),
    };
    let checkout = resolve_real_path(&context.working_folder)
        .await
        .map_err(failed)?;
    let target = resolve_real_path(&checkout.join(requested))
        .await
        .map_err(failed)?;
    if context.permission_level == PermissionLevel::Sandboxed && !target.starts_with(&checkout) {
        return Err(failed("The file is outside the working folder."));
    }
    // Include the chosen directory itself in the no-follow walk in case it was swapped.
    let root = target
        .ancestors()
        .last()
        .expect("an absolute path has a root")
        .to_owned();
    let (send, mut receive) = mpsc::channel(1);
    let cancel = context.cancel.clone();
    let scan = tokio::task::spawn_blocking(move || scan(&target, &patterns, &send, &cancel));
    let mut items = Vec::new();
    while let Some(paths) = receive.recv().await {
        for path in paths {
            check_running(context)?;
            let name = path
                .file_name()
                .expect("a matched file has a name")
                .to_string_lossy()
                .into_owned();
            let relative = path.strip_prefix(&root).map_err(failed)?.to_owned();
            let folder = root.clone();
            let file = tokio::task::spawn_blocking(move || open_regular_file(&folder, &relative))
                .await
                .map_err(failed)?
                .map_err(failed)?;
            let RegularFileOpen::Opened(file) = file else {
                return Err(failed(format!(
                    "{} is no longer a regular file.",
                    path.display()
                )));
            };
            let file = tokio::fs::File::from_std(file);
            let size = file.metadata().await.map_err(failed)?.len();
            let output = StepArtifact {
                name,
                media_type: media_type.to_owned(),
                saved: false,
                source: ArtifactSource::Stream {
                    reader: Box::new(file),
                    size: Some(size),
                },
            };
            let mut item = data_item(json!({"path": path.to_string_lossy()}));
            attach(
                &mut item,
                "data".to_owned(),
                publish(context, output).await?,
            );
            items.push(item);
        }
    }
    scan.await.map_err(failed)??;
    Ok(items)
}

fn scan(
    target: &Path,
    patterns: &[String],
    send: &mpsc::Sender<Vec<PathBuf>>,
    cancel: &CancellationToken,
) -> Result<(), StepFailure> {
    let meta = target.symlink_metadata().map_err(failed)?;
    let root = if meta.is_dir() {
        target
    } else if meta.is_file() {
        target.parent().expect("a file has a parent")
    } else {
        return Err(failed("Choose a regular file or folder."));
    };
    let mut batch = Vec::with_capacity(BATCH);
    let select = |paths: Vec<PathBuf>| {
        let relative = paths
            .iter()
            .map(|path| {
                glob_path(
                    path.strip_prefix(root)
                        .expect("walked paths have the given root"),
                )
            })
            .collect::<Vec<_>>();
        let mask = matches(patterns, &relative).map_err(failed)?;
        let matched = paths
            .into_iter()
            .zip(mask)
            .filter_map(|(path, include)| include.then_some(path))
            .collect();
        send.blocking_send(matched)
            .map_err(|_closed| failed("The file read was canceled."))
    };
    for entry in WalkDir::new(target)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        if cancel.is_cancelled() || send.is_closed() {
            return Err(failed("The file read was canceled."));
        }
        let entry = entry.map_err(failed)?;
        if entry.file_type().is_file() {
            batch.push(entry.into_path());
            if batch.len() == BATCH {
                select(std::mem::take(&mut batch))?;
            }
        }
    }
    select(batch)
}
