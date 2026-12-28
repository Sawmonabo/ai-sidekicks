//! A conversation's writes wait for their checkpoint copies. Register overlapping requests in
//! dispatch order before spawning any work, including reads, copy sources and open handles.
//! Requests on unrelated paths can proceed while a copy is held.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_platforms::{PathRules, Spawner};
use sidekicks_provider::port::edit_checkpoint::{
    AdmittedEdit, EditCaller, EditCapture, EditCheckpointRequest, WRITE_COPY_BOUND,
};
use sidekicks_provider::wsl::file_edits::FileEdits;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::CodexExecRelay;
use super::executor::{CodexExecutor, ExecutorProcess, RelayConnectionId};
use super::message::{ClientParams, RoutedMessage, text_of};
use super::methods::FS_CLOSE_METHOD;
use super::session_environments::{SessionEnvironment, SessionEnvironmentKind};

pub(super) mod confirmation;
use confirmation::{Confirmations, Pending};

/// A connection's limit on outstanding file work and the lifetime of that work.
pub(super) struct FileConnection {
    pub(super) slots: Arc<Semaphore>,
    pub(super) confirmations: Arc<Confirmations>,
    pub(super) closed: CancellationToken,
    pub(super) environment: Option<SessionEnvironment>,
}

/// The session delivery keeps this alive while its file change is in flight.
pub(crate) struct RelayedFileChange {
    environment: SessionEnvironment,
    tool_call_id: ToolCallId,
    run: Option<RunId>,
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
    place: Option<WslPlace>,
    operation: FileOperation,
    handle: Option<(RelayConnectionId, String)>,
    aliases: Vec<PathBuf>,
    recursive: bool,
}

#[derive(Default)]
struct Prepared<'a> {
    kept: Vec<Pending>,
    uncovered: Option<BoxFuture<'a, ()>>,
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
        environment: SessionEnvironment,
        tool_call_id: ToolCallId,
        run: Option<RunId>,
        paths: Vec<PathBuf>,
    ) -> Arc<RelayedFileChange> {
        let change = Arc::new(RelayedFileChange {
            environment,
            tool_call_id,
            run,
            paths,
        });
        let mut changes = lock(&self.write_holds.changes);
        changes.retain(|change| change.strong_count() != 0);
        changes.push(Arc::downgrade(&change));
        change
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
        let environment = client.environment.and_then(|environment| {
            let caller = match environment.kind {
                SessionEnvironmentKind::Conversation => EditCaller::Session,
                SessionEnvironmentKind::Agent(agent) => EditCaller::Agent(agent),
                SessionEnvironmentKind::Copy => return None,
            };
            Some((environment, caller))
        });
        let place = match executor.process() {
            Some(ExecutorProcess::Guest(place, _)) => Some(place.clone()),
            _ => None,
        };
        let Some(mut touch) = FileTouch::read(connection, name, params, place) else {
            if let Some((environment, _)) = environment
                && (matches!(name, "fs/writeFile" | "fs/remove" | "fs/copy")
                    || (name == "fs/open"
                        && params.mode.and_then(text_of).as_deref() == Some("replace")))
            {
                tracing::warn!(session_id = %environment.session_id, method = name,
                    "the executor's file path could not be represented for a checkpoint");
            }
            return Some(line);
        };
        let follows = matches!(name, "fs/open" | "fs/copy")
            || params
                .follow_symlinks
                .is_none_or(|raw| raw.get() != "false");
        // Both native executors reject recursive no-follow removal before any filesystem access.
        let unsupported = name == "fs/remove" && touch.recursive && !follows;
        let write = environment
            .zip(touch.operation.written_path())
            .filter(|_| !unsupported)
            .map(|((environment, fallback), path)| {
                let change = self.write_holds.file_change(environment, &path);
                EditCheckpointRequest {
                    session_id: environment.session_id,
                    tool_call_id: change.as_ref().map(|change| change.tool_call_id.clone()),
                    // A matched item without a current owner must never be
                    // reassigned to the next turn on the same connection.
                    caller: change.map_or(fallback, |change| {
                        change.run.map_or(EditCaller::Unidentified, EditCaller::Run)
                    }),
                    distribution: touch.place.clone(),
                    path,
                }
            });
        let handle = matches!(name, "fs/writeBlock" | FS_CLOSE_METHOD);
        if write.is_none()
            && !self.write_holds.has_pending()
            && !(handle && client.confirmations.has_handles())
        {
            return Some(line);
        }
        if let Some((_, handle)) = &touch.handle
            && let Some(path) = client.confirmations.path(handle)
        {
            touch.aliases.push(path);
        }
        let finishing = matches!(
            name,
            "fs/writeFile" | "fs/remove" | "fs/copy" | FS_CLOSE_METHOD
        );
        let mut ended = executor.ended();
        let slot = tokio::select! {
            biased;
            () = client.closed.cancelled() => {
                executor.cancel_file_request(&line);
                return None;
            },
            _ = ended.wait_for(|ended| *ended) => return None,
            slot = Arc::clone(&client.slots).acquire_owned() => {
                slot.expect("the file slots stay open")
            }
        };
        // Reserve before looking up even the first path. Resolution can finish out of order.
        let (held, ahead) = self.write_holds.register();
        let checkpoint = self.dependencies.edit_checkpoint.port().cloned();
        let executor = Arc::downgrade(executor);
        let stopped = self.write_holds.stopped.clone();
        let spawner = self.dependencies.spawner.clone();
        let tasks = self.dependencies.tasks.clone();
        self.dependencies.tasks.spawn(async move {
            let prepare = async {
                let start = Instant::now();
                let admission = async {
                    let request = write.as_ref()?;
                    let Some(checkpoint) = &checkpoint else {
                        tracing::warn!(
                            session_id = %request.session_id,
                            "a Codex edit has no checkpoint service"
                        );
                        return None;
                    };
                    checkpoint.admit(request.clone()).await
                };
                let (resolved, accepted) = tokio::join!(
                    tokio::time::timeout(WRITE_COPY_BOUND, touch.resolve(&spawner, follows)),
                    tokio::time::timeout(WRITE_COPY_BOUND, admission),
                );
                let remaining = WRITE_COPY_BOUND.saturating_sub(start.elapsed());
                let touch = touch.wait_for_turn(&held, ahead).await;
                let Some(request) = &write else {
                    return Prepared::default();
                };
                let accepted = match accepted {
                    Ok(Some(edit)) => edit,
                    Ok(None) => return Prepared::default(),
                    Err(_) => {
                        // An expired acquisition cannot select a newer point.
                        tracing::warn!(
                            session_id = %request.session_id,
                            "the edit's checkpoint could not be selected in time"
                        );
                        return Prepared::default();
                    }
                };
                let disk = resolved.unwrap_or_else(|elapsed| {
                    Err(io::Error::new(io::ErrorKind::TimedOut, elapsed))
                });
                touch
                    .keep(accepted, &client.confirmations, request, disk, remaining)
                    .await
            };
            let prepared = tokio::select! {
                biased;
                _ = ended.wait_for(|ended| *ended) => return,
                () = stopped.cancelled() => None,
                () = client.closed.cancelled() => None,
                failed = prepare => Some(failed),
            };
            if let Some(executor) = executor.upgrade() {
                let Some(result) = prepared else {
                    executor.cancel_file_request(&line);
                    return;
                };
                let (finished, done) = oneshot::channel();
                let observe = !result.kept.is_empty() || handle;
                if observe {
                    client.observe(&executor, &line, result.kept, &tasks, finished);
                }
                let sent = executor.send_file_line(
                    connection,
                    line,
                    client.closed.clone(),
                    stopped.clone(),
                );
                drop(executor);
                let forward = async move {
                    sent.await;
                    if observe && finishing {
                        // Hold overlaps through the checked post-read, bounded
                        // even when the executor never sends its response.
                        tokio::select! {
                            _ = tokio::time::timeout(WRITE_COPY_BOUND, done) => {}
                            _ = ended.wait_for(|ended| *ended) => {}
                            () = client.closed.cancelled() => {}
                            () = stopped.cancelled() => {}
                        }
                    }
                    drop(held);
                    drop(slot);
                };
                if let Some(uncovered) = result.uncovered {
                    // The failure belongs to the original selection. A stalled
                    // report must never delay release or pin the overlap slot.
                    let (reported, ()) = tokio::join!(
                        biased;
                        tokio::time::timeout(WRITE_COPY_BOUND, uncovered),
                        forward,
                    );
                    if reported.is_err() {
                        tracing::warn!("an uncovered file edit could not be recorded in time");
                    }
                } else {
                    forward.await;
                }
            }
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

    fn file_change(
        &self,
        environment: SessionEnvironment,
        path: &Path,
    ) -> Option<Arc<RelayedFileChange>> {
        let changes = lock(&self.changes);
        let mut candidates = changes
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|change| change.environment == environment)
            .filter(|change| {
                change
                    .paths
                    .iter()
                    .any(|changed| changed.as_os_str() == path.as_os_str())
            });
        let first = candidates.next()?;
        candidates.next().is_none().then_some(first)
    }
}

impl Drop for WriteHolds {
    fn drop(&mut self) {
        self.stopped.cancel();
    }
}

impl FileTouch {
    fn read(
        connection: RelayConnectionId,
        name: &str,
        params: &ClientParams<'_>,
        place: Option<WslPlace>,
    ) -> Option<Self> {
        let read_path = |raw| path_of(raw, place.is_some());
        let path = || read_path(params.path?);
        let operation = match name {
            "fs/writeFile" => FileOperation::Replace(path()?),
            "fs/open" if params.mode.and_then(text_of).as_deref() == Some("replace") => {
                FileOperation::Replace(path()?)
            }
            "fs/remove" => FileOperation::Remove(path()?),
            "fs/copy" => FileOperation::Copy {
                source: read_path(params.source_path?)?,
                destination: read_path(params.destination_path?)?,
            },
            "fs/readFile" | "fs/open" | "fs/getMetadata" | "fs/canonicalize"
            | "fs/readDirectory" | "fs/walk" | "fs/createDirectory" => {
                FileOperation::Read(vec![path()?])
            }
            "fs/getMetadataBatch" => {
                let paths = serde_json::from_str::<Vec<&RawValue>>(params.paths?.get()).ok()?;
                FileOperation::Read(paths.into_iter().filter_map(read_path).collect())
            }
            "fs/readBlock" | "fs/writeBlock" | FS_CLOSE_METHOD => FileOperation::Handle,
            _ => return None,
        };
        let handle = params
            .handle_id
            .and_then(text_of)
            .map(|id| (connection, id));
        Some(Self {
            place,
            operation,
            handle,
            aliases: Vec::new(),
            recursive: params
                .recursive
                .map_or(name == "fs/remove", |raw| raw.get() == "true"),
        })
    }

    // Keep both spellings when resolving a link. A later unlink names the link, and a later
    // write through it names its target.
    async fn resolve(&mut self, spawner: &Spawner, follows: bool) -> io::Result<FileEdits> {
        let place = if matches!(self.operation, FileOperation::Handle) {
            None
        } else {
            self.place.as_ref()
        };
        let mut disk = FileEdits::open(spawner, place).await?;
        if !follows {
            // The executor rejects a link in *any* component. The checkpoint
            // reads through no link under its verified root either.
            return Ok(disk);
        }
        match &mut self.operation {
            FileOperation::Read(paths) => {
                for path in paths {
                    resolve_alias(&mut disk, path, follows, &mut self.aliases).await?;
                }
            }
            FileOperation::Replace(path) => {
                resolve_alias(&mut disk, path, follows, &mut self.aliases).await?;
            }
            // Removing a link unlinks the entry. Copying reads a link as a link.
            FileOperation::Remove(path) => {
                resolve_alias(&mut disk, path, false, &mut self.aliases).await?;
            }
            FileOperation::Copy {
                source,
                destination,
            } => {
                resolve_alias(&mut disk, source, false, &mut self.aliases).await?;
                // Preserve the entry itself for a source link. Also register
                // the followed destination for regular file copies.
                resolve_alias(&mut disk, destination, false, &mut self.aliases).await?;
                let followed = disk.resolve(destination, true).await?;
                if followed != *destination {
                    self.aliases.push(followed);
                }
            }
            FileOperation::Handle => {}
        }
        Ok(disk)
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
            if self.place != previous.place {
                continue;
            }
            let same_handle = self.handle.is_some() && self.handle == previous.handle;
            if same_handle
                && matches!(self.operation, FileOperation::Handle)
                && self.aliases.is_empty()
            {
                self.aliases.extend(previous.paths().map(Path::to_owned));
            }
            if same_handle
                || self.paths().any(|path| {
                    previous
                        .paths()
                        .any(|other| overlap(path, other, self.place.is_some()))
                })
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
}

impl FileTouch {
    async fn keep<'service>(
        &self,
        edit: AdmittedEdit<'service>,
        confirmations: &Confirmations,
        request: &EditCheckpointRequest,
        resolved: io::Result<FileEdits>,
        remaining: Duration,
    ) -> Prepared<'service> {
        let session_id = request.session_id;
        let mut prepared = Prepared::default();
        let AdmittedEdit { source, record } = edit;
        let copies = async {
            let disk = resolved?;
            let checkout = source.await.ok_or(io::ErrorKind::PermissionDenied)?;
            let mut paths = match &self.operation {
                FileOperation::Replace(_) => None,
                FileOperation::Remove(path) => {
                    Some(disk.paths(&checkout, path, None, self.recursive).await?)
                }
                FileOperation::Copy {
                    source,
                    destination,
                } => Some(
                    disk.paths(&checkout, source, Some(destination), self.recursive)
                        .await?,
                ),
                FileOperation::Read(_) | FileOperation::Handle => return Ok::<_, io::Error>(()),
            };
            loop {
                let (path, copy_source) = if let Some(paths) = &mut paths {
                    let Some(entry) = paths.next().await? else {
                        break;
                    };
                    (entry.path, entry.source)
                } else {
                    (self.operation.written_path().expect("a write"), None)
                };
                if let Some(receipt) = record(EditCapture::Keep {
                    path: path.clone(),
                    copy_source,
                })
                .await
                {
                    let pending = confirmations
                        .keep(request, &path, receipt)
                        .ok_or(io::ErrorKind::OutOfMemory)?;
                    prepared.kept.push(pending);
                }
                if paths.is_none() {
                    break;
                }
            }
            Ok(())
        };
        match tokio::time::timeout(remaining, copies).await {
            Ok(Ok(())) => return prepared,
            Ok(Err(error)) => tracing::warn!(%session_id, error = &error as &(dyn Error + 'static),
                    "the files of a Codex edit could not be resolved"),
            Err(_elapsed) => tracing::warn!(%session_id, "a Codex edit's copy timed out"),
        }
        prepared.uncovered = Some(Box::pin(async move {
            drop(record(EditCapture::Uncovered).await);
        }));
        prepared
    }
}

fn overlap(left: &Path, right: &Path, guest: bool) -> bool {
    if guest {
        let under = |left: &str, right: &str| {
            left.strip_prefix(right.trim_end_matches('/'))
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        };
        let Some((left, right)) = left.to_str().zip(right.to_str()) else {
            return true;
        };
        return under(left, right) || under(right, left);
    }
    let left = PathRules::NATIVE.comparable_components(left);
    let right = PathRules::NATIVE.comparable_components(right);
    left.starts_with(&right) || right.starts_with(&left)
}

async fn resolve_alias(
    disk: &mut FileEdits,
    path: &mut PathBuf,
    follows: bool,
    aliases: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let resolved = disk.resolve(path, follows).await?;
    if path.as_os_str() != resolved.as_os_str() {
        aliases.push(std::mem::replace(path, resolved));
    }
    Ok(())
}

fn path_of(value: &RawValue, guest: bool) -> Option<PathBuf> {
    let text = text_of(value)?;
    let rules = if guest {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    let path = if let Some(encoded) = text.strip_prefix("file:///%00/bad/path/") {
        // PathUri uses native bytes when a normal URI would name a different
        // platform's path, for example a POSIX directory called "C:".
        let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        if URL_SAFE_NO_PAD.encode(&bytes) != encoded {
            return None;
        }
        let decoded = match rules {
            PathRules::Posix => {
                let path = String::from_utf8(bytes).ok()?;
                let first = path.split('/').find(|name| !name.is_empty())?;
                if !matches!(first.as_bytes(), [drive, b':' | b'|'] if drive.is_ascii_alphabetic())
                {
                    return None;
                }
                path
            }
            PathRules::Windows => {
                let (units, extra) = bytes.as_chunks::<2>();
                if !extra.is_empty() {
                    return None;
                }
                let units: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
                let path = String::from_utf16(&units).ok()?;
                if url::Url::from_file_path(&path)
                    .is_ok_and(|url| url.host_str() != Some("") && is_windows_uri(&url))
                {
                    return None;
                }
                path
            }
        };
        PathBuf::from(decoded)
    } else if text.starts_with("file:") {
        if !text.starts_with("file:/") || text.chars().any(char::is_control) {
            return None;
        }
        let url = url::Url::parse(&text).ok()?;
        if url.query().is_some()
            || url.fragment().is_some()
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        if is_windows_uri(&url) != rules.has_drive_letters() {
            return None;
        }
        let encoded = url.path();
        for (index, _) in encoded.match_indices('%') {
            if !encoded
                .as_bytes()
                .get(index + 1..index + 3)?
                .iter()
                .all(u8::is_ascii_hexdigit)
            {
                return None;
            }
        }
        if rules.has_drive_letters()
            && url.path_segments()?.any(|segment| {
                percent_encoding::percent_decode_str(segment)
                    .any(|byte| matches!(byte, b'/' | b'\\'))
            })
        {
            return None;
        }
        if guest {
            PathBuf::from(
                percent_encoding::percent_decode_str(encoded)
                    .decode_utf8()
                    .ok()?
                    .as_ref(),
            )
        } else {
            url.to_file_path().ok()?
        }
    } else {
        PathBuf::from(text)
    };
    let name = path.to_str()?;
    (!name.contains('\0')
        && rules.names_complete_location(name)
        && !name
            .split(|character| rules.is_separator(character))
            .any(|part| part == ".."))
    .then_some(path)
}

fn is_windows_uri(url: &url::Url) -> bool {
    url.host_str().is_some()
        || url
            .path_segments()
            .and_then(|mut parts| parts.find(|part| !part.is_empty()))
            .is_some_and(|first| {
                matches!(first.as_bytes(),
            [drive, b':'] | [drive, b'%', b'3', b'A' | b'a'] if drive.is_ascii_alphabetic())
            })
}
