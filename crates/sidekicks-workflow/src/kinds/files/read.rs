//! Enumerate matching files off the executor, passing at most one pending batch of paths.
//! The opened file, never its contents, crosses into the publishing service.

use crate::wsl::{self, Request};
use sidekicks_platforms::wsl::WslStream;
use std::io;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt as _;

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
    let mut items = Vec::new();
    if let Some(mut stream) = wsl::open(context, Request::Read).await.map_err(failed)? {
        stream
            .reply(&(
                &context.working_folder,
                requested,
                patterns,
                context.permission_level,
            ))
            .await
            .map_err(failed)?;
        while let Some((path, name, size)) = stream
            .read_reply::<Option<(PathBuf, String, u64)>>()
            .await
            .map_err(failed)?
        {
            check_running(context)?;
            let (reader, mut writer) = tokio::io::duplex(64 * 1024);
            let source = ArtifactSource::Stream {
                reader: Box::new(reader),
                size: Some(size),
            };
            let transfer = async {
                let count = tokio::io::copy(&mut (&mut stream).take(size), &mut writer)
                    .await
                    .map_err(failed)?;
                drop(writer);
                if count != size {
                    return Err(failed("The file ended before the expected size."));
                }
                Ok(())
            };
            let (item, ()) = tokio::try_join!(
                publish_file(context, media_type, path, name, source),
                transfer
            )?;
            items.push(item);
        }
    } else {
        let mut files = Files::start(
            &context.working_folder,
            requested,
            patterns,
            context.permission_level,
            context.cancel.clone(),
        )
        .await
        .map_err(failed)?;
        while let Some((path, name, size, file)) = files.next().await.map_err(failed)? {
            let source = ArtifactSource::Stream {
                reader: Box::new(file),
                size: Some(size),
            };
            items.push(publish_file(context, media_type, path, name, source).await?);
        }
    }
    Ok(items)
}

async fn publish_file(
    context: &StepContext,
    media_type: &str,
    path: PathBuf,
    name: String,
    source: ArtifactSource,
) -> Result<sidekicks_contracts::workflow::definition::item::WorkflowItem, StepFailure> {
    let output = StepArtifact {
        name,
        media_type: media_type.to_owned(),
        saved: false,
        source,
    };
    let mut item = data_item(json!({"path": path.to_string_lossy()}));
    attach(
        &mut item,
        "data".to_owned(),
        publish(context, output).await?,
    );
    Ok(item)
}

/// Walks and opens Linux paths on the same side of the stream.
pub(crate) async fn serve(mut stream: WslStream) -> io::Result<()> {
    let (working, requested, patterns, level): (PathBuf, PathBuf, Vec<String>, PermissionLevel) =
        stream.read_reply().await?;
    let cancel = CancellationToken::new();
    let _stop = cancel.clone().drop_guard();
    let mut files = Files::start(&working, &requested, patterns, level, cancel.clone()).await?;
    let (mut receiver, mut sender) = stream.split();
    tokio::select! {
        closed=receiver.read_u8()=>Err(closed.err().unwrap_or_else(||io::Error::other("Unexpected file read input."))),
        result=async {
            while let Some((path,name,size,mut file))=files.next().await?{
                sender.reply(&Some((path,name,size))).await?;
                let copied=tokio::io::copy(&mut (&mut file).take(size),&mut sender).await?;
                if copied!=size || file.read(&mut [0]).await?!=0{
                    return Err(io::Error::other("The file changed while it was being read."));
                }
            }
            sender.reply(&None::<()>).await
        }=>result
    }
}

struct Files {
    root: PathBuf,
    cancel: CancellationToken,
    scan: Option<tokio::task::JoinHandle<io::Result<()>>>,
    batches: mpsc::Receiver<Vec<PathBuf>>,
    paths: std::vec::IntoIter<PathBuf>,
}

impl Files {
    async fn start(
        working: &Path,
        requested: &Path,
        patterns: Vec<String>,
        level: PermissionLevel,
        cancel: CancellationToken,
    ) -> io::Result<Self> {
        let checkout = resolve_real_path(working).await?;
        let target = resolve_real_path(&checkout.join(requested)).await?;
        if level == PermissionLevel::Sandboxed && !target.starts_with(&checkout) {
            return Err(io::Error::other("The file is outside the working folder."));
        }
        // Include the chosen directory itself in the no-follow walk in case it was swapped.
        let root = target
            .ancestors()
            .last()
            .expect("an absolute path has a root")
            .to_owned();
        let (send, batches) = mpsc::channel(1);
        let stop = cancel.clone();
        let task = tokio::task::spawn_blocking(move || scan(&target, &patterns, &send, &stop));
        Ok(Self {
            root,
            cancel,
            scan: Some(task),
            batches,
            paths: Vec::new().into_iter(),
        })
    }

    async fn next(&mut self) -> io::Result<Option<(PathBuf, String, u64, tokio::fs::File)>> {
        let path = loop {
            if self.cancel.is_cancelled() {
                return Err(io::Error::other("The file read was canceled."));
            }
            if let Some(path) = self.paths.next() {
                break path;
            }
            let Some(paths) = self.batches.recv().await else {
                if let Some(scan) = self.scan.take() {
                    scan.await.map_err(io::Error::other)??;
                }
                return Ok(None);
            };
            self.paths = paths.into_iter();
        };
        let name = path
            .file_name()
            .expect("a matched file has a name")
            .to_string_lossy()
            .into_owned();
        let relative = path
            .strip_prefix(&self.root)
            .map_err(io::Error::other)?
            .to_owned();
        let folder = self.root.clone();
        let opened = tokio::task::spawn_blocking(move || open_regular_file(&folder, &relative))
            .await
            .map_err(io::Error::other)??;
        let RegularFileOpen::Opened(file) = opened else {
            return Err(io::Error::other(format!(
                "{} is no longer a regular file.",
                path.display()
            )));
        };
        let file = tokio::fs::File::from_std(file);
        let size = file.metadata().await?.len();
        Ok(Some((path, name, size, file)))
    }
}

fn scan(
    target: &Path,
    patterns: &[String],
    send: &mpsc::Sender<Vec<PathBuf>>,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let meta = target.symlink_metadata()?;
    let root = if meta.is_dir() {
        target
    } else if meta.is_file() {
        target.parent().expect("a file has a parent")
    } else {
        return Err(io::Error::other("Choose a regular file or folder."));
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
        let mask = matches(patterns, &relative).map_err(io::Error::other)?;
        let matched = paths
            .into_iter()
            .zip(mask)
            .filter_map(|(path, include)| include.then_some(path))
            .collect();
        send.blocking_send(matched)
            .map_err(|_closed| io::Error::other("The file read was canceled."))
    };
    for entry in WalkDir::new(target)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        if cancel.is_cancelled() || send.is_closed() {
            return Err(io::Error::other("The file read was canceled."));
        }
        let entry = entry.map_err(io::Error::other)?;
        if entry.file_type().is_file() {
            batch.push(entry.into_path());
            if batch.len() == BATCH {
                select(std::mem::take(&mut batch))?;
            }
        }
    }
    select(batch)
}
