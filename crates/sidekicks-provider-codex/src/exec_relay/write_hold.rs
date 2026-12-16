//! A conversation's writes wait for their checkpoint copies. Register overlapping requests in
//! dispatch order before spawning any work, including reads, copy sources and open handles.
//! Requests on unrelated paths can proceed while a copy is held.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::value::RawValue;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::port::edit_checkpoint::{EditCheckpoint, EditCheckpointRequest};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::CodexExecRelay;
use super::executor::{CodexExecutor, RelayConnectionId};
use super::message::{ClientParams, RoutedMessage, text_of};
use super::methods::FS_CLOSE_METHOD;
use super::session_environments::{SessionEnvironment, SessionEnvironmentKind};

/// How long a held write waits for its copies before it goes on uncovered.
pub(super) const WRITE_COPY_BOUND: Duration = Duration::from_secs(10);

/// A connection's limit on outstanding file work and the lifetime of that work.
pub(super) struct FileConnection {
    pub(super) slots: Arc<Semaphore>,
    pub(super) closed: CancellationToken,
    pub(super) environment: Option<SessionEnvironment>,
}

/// The session delivery keeps this alive while its file change is in flight.
pub(crate) struct RelayedFileChange {
    session_id: SessionId,
    tool_call_id: ToolCallId,
    paths: Vec<PathBuf>,
}

/// The relay observes outstanding requests and open changes without prolonging either.
#[derive(Default)]
pub(super) struct WriteHolds {
    pending: Mutex<Vec<Weak<FileRegistration>>>,
    changes: Mutex<Vec<Weak<RelayedFileChange>>>,
    stopped: CancellationToken,
}

// One publication supplies the names to compare. Dropping the sender releases the request.
type FileRegistration = watch::Sender<Option<Arc<FileTouch>>>;
type EarlierFile = watch::Receiver<Option<Arc<FileTouch>>>;

struct FileTouch {
    operation: FileOperation,
    handle: Option<(RelayConnectionId, String)>,
    aliases: Vec<PathBuf>,
}

enum FileOperation {
    Read(Vec<PathBuf>),
    Replace(PathBuf),
    Remove(PathBuf),
    Copy {
        source: PathBuf,
        destination: PathBuf,
    },
    Handle,
}

impl FileConnection {
    // A full connection waits for a slot instead of bypassing a pending copy.
    pub(super) const CAPACITY: usize = 64;
}

impl CodexExecRelay {
    /// Associates the changed paths with the item's tool call until delivery settles the item.
    pub(crate) fn track_file_change(
        &self,
        session_id: SessionId,
        item_id: &str,
        paths: Vec<PathBuf>,
    ) -> Option<Arc<RelayedFileChange>> {
        let tool_call_id = ToolCallId::new(item_id.to_owned())
            .inspect_err(|_| {
                tracing::warn!(%session_id, item_id, "a Codex file change has an invalid call id");
            })
            .ok()?;
        let change = Arc::new(RelayedFileChange {
            session_id,
            tool_call_id,
            paths,
        });
        let mut changes = lock(&self.write_holds.changes);
        changes.retain(|change| change.strong_count() != 0);
        changes.push(Arc::downgrade(&change));
        Some(change)
    }

    /// Returns the line for ordinary forwarding unless the relay took it for a file hold.
    pub(super) async fn take_file_touch(
        &self,
        executor: &Arc<CodexExecutor>,
        connection: RelayConnectionId,
        message: &RoutedMessage<'_, ClientParams<'_>>,
        line: String,
    ) -> Option<String> {
        let Some((name, params)) = message.method.as_deref().zip(message.params.as_ref()) else {
            return Some(line);
        };
        if !name.starts_with("fs/") {
            return Some(line);
        }
        let Some(client) = executor.file_connection(connection) else {
            executor.cancel_file_request(&line);
            return None;
        };
        let session = client
            .environment
            .filter(|environment| environment.kind == SessionEnvironmentKind::Conversation)
            .map(|conversation| conversation.session_id);
        let Some(mut touch) = FileTouch::read(connection, name, params) else {
            return Some(line);
        };
        let write = session.zip(touch.operation.written_path());
        if write.is_none() && !self.write_holds.has_pending() {
            return Some(line);
        }
        let follows = name == "fs/open"
            || params
                .follow_symlinks
                .is_none_or(|raw| raw.get() != "false");
        let mut ended = executor.ended();
        let slot = tokio::select! {
            biased;
            () = client.closed.cancelled() => {
                executor.cancel_file_request(&line);
                return None;
            },
            _ = ended.wait_for(|ended| *ended) => return None,
            slot = client.slots.acquire_owned() => slot.expect("the file slots stay open"),
        };
        // Reserve before looking up even the first path. Resolution can finish out of order.
        let (held, ahead) = self.write_holds.register();
        let checkpoint = self.dependencies.edit_checkpoint.port().cloned();
        let relay = self.me.clone();
        let executor = Arc::downgrade(executor);
        let stopped = self.write_holds.stopped.clone();
        self.dependencies.tasks.spawn(async move {
            let _slot = slot;
            let prepare = async {
                let start = Instant::now();
                let resolved = tokio::time::timeout(WRITE_COPY_BOUND, touch.resolve(follows))
                    .await
                    .unwrap_or_else(|elapsed| {
                        Err(io::Error::new(io::ErrorKind::TimedOut, elapsed))
                    });
                // Waiting for earlier requests is independent of this request's own copy budget.
                let remaining = WRITE_COPY_BOUND.saturating_sub(start.elapsed());
                let touch = touch.wait_for_turn(&held, ahead).await;
                let (session_id, path) = write?;
                let Some(checkpoint) = checkpoint else {
                    tracing::warn!(%session_id, "a Codex edit has no checkpoint service");
                    return None;
                };
                let tool_call = || {
                    relay
                        .upgrade()
                        .and_then(|relay| relay.write_holds.tool_call(session_id, &path))
                };
                let request = EditCheckpointRequest {
                    session_id,
                    tool_call_id: tool_call(),
                    path: path.clone(),
                };
                let mut failed = touch
                    .operation
                    .keep(&*checkpoint, request, resolved, remaining)
                    .await?;
                // The item can arrive on the service's other connection during a long copy.
                if failed.tool_call_id.is_none() {
                    failed.tool_call_id = tool_call();
                }
                Some((checkpoint, failed))
            };
            let prepared = tokio::select! {
                biased;
                _ = ended.wait_for(|ended| *ended) => return,
                () = stopped.cancelled() => None,
                () = client.closed.cancelled() => None,
                failed = prepare => Some(failed),
            };
            if let Some(executor) = executor.upgrade() {
                let Some(failed) = prepared else {
                    executor.cancel_file_request(&line);
                    return;
                };
                let sent = executor.send_file_line(connection, line, client.closed, stopped);
                drop(executor);
                if let Some((checkpoint, request)) = failed {
                    // Release the write at the deadline even if recording its failure needs time.
                    // A later edit waits until that record protects the first version.
                    tokio::join!(biased; checkpoint.record_uncovered(request), sent);
                } else {
                    sent.await;
                }
            }
            drop(held);
        });
        None
    }
}

impl WriteHolds {
    fn has_pending(&self) -> bool {
        lock(&self.pending)
            .iter()
            .any(|request| request.strong_count() != 0)
    }

    fn register(&self) -> (Arc<FileRegistration>, Vec<EarlierFile>) {
        let held = Arc::new(watch::Sender::new(None));
        let mut ahead = Vec::new();
        let mut pending = lock(&self.pending);
        pending.retain(|previous| {
            if let Some(previous) = previous.upgrade() {
                ahead.push(previous.subscribe());
                true
            } else {
                false
            }
        });
        pending.push(Arc::downgrade(&held));
        (held, ahead)
    }

    fn tool_call(&self, session_id: SessionId, path: &Path) -> Option<ToolCallId> {
        let changes = lock(&self.changes);
        let mut candidates = changes
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|change| change.session_id == session_id)
            .filter(|change| change.paths.iter().any(|changed| overlap(changed, path)));
        let first = candidates.next()?;
        candidates
            .next()
            .is_none()
            .then(|| first.tool_call_id.clone())
    }
}

impl Drop for WriteHolds {
    fn drop(&mut self) {
        self.stopped.cancel();
    }
}

impl FileTouch {
    fn read(connection: RelayConnectionId, name: &str, params: &ClientParams<'_>) -> Option<Self> {
        let path = || path_of(params.path?);
        let operation = match name {
            "fs/writeFile" => FileOperation::Replace(path()?),
            "fs/open" if params.mode.and_then(text_of).as_deref() == Some("replace") => {
                FileOperation::Replace(path()?)
            }
            "fs/remove" => FileOperation::Remove(path()?),
            "fs/copy" => FileOperation::Copy {
                source: path_of(params.source_path?)?,
                destination: path_of(params.destination_path?)?,
            },
            "fs/readFile" | "fs/open" | "fs/getMetadata" | "fs/canonicalize"
            | "fs/readDirectory" | "fs/walk" | "fs/createDirectory" => {
                FileOperation::Read(vec![path()?])
            }
            "fs/getMetadataBatch" => {
                let paths = serde_json::from_str::<Vec<&RawValue>>(params.paths?.get()).ok()?;
                FileOperation::Read(paths.into_iter().filter_map(path_of).collect())
            }
            "fs/readBlock" | "fs/writeBlock" | FS_CLOSE_METHOD => FileOperation::Handle,
            _ => return None,
        };
        let handle = params
            .handle_id
            .and_then(text_of)
            .map(|id| (connection, id));
        Some(Self {
            operation,
            handle,
            aliases: Vec::new(),
        })
    }

    // Keep both spellings when resolving a link. A later unlink names the link, and a later
    // write through it names its target.
    async fn resolve(&mut self, follows: bool) -> io::Result<()> {
        match &mut self.operation {
            FileOperation::Read(paths) => {
                for path in paths {
                    resolve_alias(path, follows, &mut self.aliases).await?;
                }
            }
            FileOperation::Replace(path) => resolve_alias(path, follows, &mut self.aliases).await?,
            // Removing a link unlinks the entry. Copying reads a link as a link.
            FileOperation::Remove(path) => resolve_alias(path, false, &mut self.aliases).await?,
            FileOperation::Copy {
                source,
                destination,
            } => {
                resolve_alias(source, false, &mut self.aliases).await?;
                resolve_alias(destination, true, &mut self.aliases).await?;
            }
            FileOperation::Handle => {}
        }
        Ok(())
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        let (paths, source) = match &self.operation {
            FileOperation::Read(paths) => (paths.as_slice(), None),
            FileOperation::Replace(path) | FileOperation::Remove(path) => {
                (std::slice::from_ref(path), None)
            }
            FileOperation::Copy {
                source,
                destination,
            } => (std::slice::from_ref(destination), Some(source)),
            FileOperation::Handle => (&[][..], None),
        };
        paths
            .iter()
            .chain(source)
            .chain(&self.aliases)
            .map(PathBuf::as_path)
    }

    // Publish the resolved paths before waiting on the copies. All earlier overlaps count,
    // so canceling a middle request cannot let the last overtake the first.
    async fn wait_for_turn(
        mut self,
        held: &FileRegistration,
        ahead: Vec<EarlierFile>,
    ) -> Arc<Self> {
        let mut waits = Vec::new();
        for mut prior in ahead {
            let previous = prior
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|touch| touch.as_ref().cloned());
            let Some(previous) = previous else { continue };
            let same_handle = self.handle.is_some() && self.handle == previous.handle;
            if same_handle
                && matches!(self.operation, FileOperation::Handle)
                && self.aliases.is_empty()
            {
                self.aliases.extend(previous.paths().map(Path::to_owned));
            }
            if same_handle
                || self
                    .paths()
                    .any(|path| previous.paths().any(|other| overlap(path, other)))
            {
                waits.push(prior);
            }
        }
        let touch = Arc::new(self);
        held.send_replace(Some(Arc::clone(&touch)));
        for mut prior in waits {
            prior
                .changed()
                .await
                .expect_err("each request publishes its paths once");
        }
        touch
    }
}

impl FileOperation {
    fn written_path(&self) -> Option<PathBuf> {
        match self {
            Self::Replace(path)
            | Self::Remove(path)
            | Self::Copy {
                destination: path, ..
            } => Some(path.clone()),
            Self::Read(_) | Self::Handle => None,
        }
    }

    async fn keep(
        &self,
        checkpoint: &dyn EditCheckpoint,
        mut request: EditCheckpointRequest,
        resolved: io::Result<()>,
        remaining: Duration,
    ) -> Option<EditCheckpointRequest> {
        let session_id = request.session_id;
        let copies = async {
            resolved?;
            match self {
                Self::Replace(path) => {
                    request.path.clone_from(path);
                    checkpoint.keep_before_edit(request.clone()).await;
                    Ok(())
                }
                Self::Remove(path) => keep_tree(checkpoint, &mut request, path, None).await,
                Self::Copy {
                    source,
                    destination,
                } => keep_tree(checkpoint, &mut request, source, Some(destination)).await,
                Self::Read(_) | Self::Handle => Ok(()),
            }
        };
        match tokio::time::timeout(remaining, copies).await {
            Ok(Ok(())) => return None,
            Ok(Err(error)) => tracing::warn!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "the files of a Codex edit could not be resolved"
            ),
            Err(_elapsed) => tracing::warn!(%session_id, "a Codex edit's copy timed out"),
        }
        Some(request)
    }
}

async fn keep_tree(
    checkpoint: &dyn EditCheckpoint,
    request: &mut EditCheckpointRequest,
    root: &Path,
    destination: Option<&Path>,
) -> io::Result<()> {
    // A copy writes only the names present at its source, including new files in existing folders.
    let mut folders = Vec::new();
    let mut path = root.to_path_buf();
    loop {
        request.path = match destination {
            Some(destination) if path != root => destination.join(
                path.strip_prefix(root)
                    .expect("every entry is under the source"),
            ),
            Some(destination) => destination.to_path_buf(),
            None => path.clone(),
        };
        match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.is_dir() => {
                folders.push(tokio::fs::read_dir(&path).await?);
            }
            Ok(metadata) => {
                if destination.is_some() && path != root {
                    request.path = resolve(&request.path, metadata.is_file()).await?;
                }
                checkpoint.keep_before_edit(request.clone()).await;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && destination.is_none() => {
                checkpoint.keep_before_edit(request.clone()).await;
            }
            Err(error) => return Err(error),
        }
        // Bound the walk by the active directory depth, independent of how many files it names.
        path = loop {
            let Some(folder) = folders.last_mut() else {
                return Ok(());
            };
            if let Some(entry) = folder.next_entry().await? {
                break entry.path();
            }
            folders.pop();
        };
    }
}

fn overlap(left: &Path, right: &Path) -> bool {
    let left = PathRules::NATIVE.comparable_components(left);
    let right = PathRules::NATIVE.comparable_components(right);
    left.starts_with(&right) || right.starts_with(&left)
}

async fn resolve_alias(
    path: &mut PathBuf,
    follows: bool,
    aliases: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let resolved = resolve(path, follows).await?;
    if *path != resolved {
        aliases.push(std::mem::replace(path, resolved));
    }
    Ok(())
}

async fn resolve(path: &Path, follows: bool) -> io::Result<PathBuf> {
    if !follows && let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        return Ok(resolve_real_location(parent).await?.join(name));
    }
    let mut resolved = resolve_real_location(path).await?;
    // A write through a dangling link creates the missing target. Resolving just the deepest
    // existing folder would instead record the link as skipped.
    while let Some(parent) = resolved.parent() {
        match tokio::fs::symlink_metadata(&resolved).await {
            Ok(metadata) if metadata.is_symlink() => {
                let target = tokio::fs::read_link(&resolved).await?;
                resolved = resolve_real_location(&parent.join(target)).await?;
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(resolved)
}

fn path_of(value: &RawValue) -> Option<PathBuf> {
    let text = text_of(value)?;
    let path = if text.starts_with("file:") {
        url::Url::parse(&text).ok()?.to_file_path().ok()?
    } else {
        PathBuf::from(text)
    };
    path.is_absolute().then_some(path)
}
