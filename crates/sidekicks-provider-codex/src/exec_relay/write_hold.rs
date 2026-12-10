//! The hold on a session conversation's file writes: `fs/writeFile`, `fs/open` to replace,
//! `fs/remove` and `fs/copy` wait, off the relay's forward loop, until the copy of each file they
//! write over is kept, so an undo can put it back. A copy that passes [`WRITE_COPY_BOUND`] lets
//! its write go on uncovered. A read of a path a write holds waits behind it. The service's own
//! connection and a side question's copy hold nothing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::real_path;
use sidekicks_provider::port::edit_checkpoint::{EditCheckpoint, EditCheckpointRequest};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

use super::executor::{CodexExecutor, RelayConnectionId};
use super::session_environments::SessionEnvironmentKind;
use super::{CodexExecRelay, forward};

/// How long a held write waits for its copies before it goes on uncovered.
pub(super) const WRITE_COPY_BOUND: Duration = Duration::from_secs(10);

/// How many writes one connection may have held at once; past it a write goes on uncovered.
pub(super) const HELD_WRITES_PER_CONNECTION: usize = 64;

// The requests that write over or read a file's contents, the only ones the hold reads.
const FILE_TOUCH_METHODS: [&str; 5] = [
    "fs/writeFile",
    "fs/open",
    "fs/remove",
    "fs/copy",
    "fs/readFile",
];

/// What one client request does to the files it names, as the hold reads it.
#[derive(Debug, PartialEq, Eq)]
enum FileTouch {
    /// It writes over, removes or replaces these paths, whose copies are kept first.
    Writes(Vec<PathBuf>),
    /// It reads this path, which waits behind a write held on it.
    Reads(PathBuf),
}

/// The writes held on each canonical path and the count each connection holds.
#[derive(Default)]
pub(super) struct WriteHolds {
    paths: Mutex<HashMap<PathBuf, Arc<RwLock<()>>>>,
    held_by_connection: Mutex<HashMap<RelayConnectionId, usize>>,
}

/// A write whose paths are held until it is forwarded; dropping it lets reads of them on.
struct HeldWrite {
    _guards: Vec<OwnedRwLockWriteGuard<()>>,
    holds: Arc<WriteHolds>,
    connection: RelayConnectionId,
}

impl Drop for HeldWrite {
    fn drop(&mut self) {
        let mut held = lock(&self.holds.held_by_connection);
        if let Some(count) = held.get_mut(&self.connection) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.connection);
            }
        }
    }
}

impl WriteHolds {
    fn path_lock(&self, path: &Path) -> Arc<RwLock<()>> {
        let mut paths = lock(&self.paths);
        paths.retain(|_path, held| Arc::strong_count(held) > 1);
        Arc::clone(paths.entry(path.to_path_buf()).or_default())
    }

    /// Takes a place for one more of `connection`'s held writes; `false` once it holds
    /// [`HELD_WRITES_PER_CONNECTION`].
    fn take_place(&self, connection: RelayConnectionId) -> bool {
        let mut held = lock(&self.held_by_connection);
        let count = held.entry(connection).or_default();
        if *count >= HELD_WRITES_PER_CONNECTION {
            return false;
        }
        *count += 1;
        true
    }

    /// Holds `paths` for one of `connection`'s writes, taking them in canonical path order so two
    /// writes over the same paths never wait on each other; `None` once the connection holds its
    /// cap.
    async fn hold(
        self: &Arc<Self>,
        connection: RelayConnectionId,
        paths: &[PathBuf],
    ) -> Option<HeldWrite> {
        if !self.take_place(connection) {
            return None;
        }
        let mut ordered: Vec<PathBuf> = paths.to_vec();
        ordered.sort();
        ordered.dedup();
        let mut guards = Vec::with_capacity(ordered.len());
        for path in &ordered {
            guards.push(self.path_lock(path).write_owned().await);
        }
        Some(HeldWrite {
            _guards: guards,
            holds: Arc::clone(self),
            connection,
        })
    }

    /// Waits until no write holds `path`, answering a guard that keeps a new write off it until
    /// the read is forwarded.
    async fn wait_for_read(&self, path: &Path) -> OwnedRwLockReadGuard<()> {
        self.path_lock(path).read_owned().await
    }

    /// Whether a write holds `path` now, so its read must wait.
    fn is_held(&self, path: &Path) -> bool {
        lock(&self.paths)
            .get(path)
            .is_some_and(|held| held.try_read().is_err())
    }
}

/// What the request `method` with `params` does to the files it names: `None` for one that
/// touches no file's contents (`fs/createDirectory`, `fs/writeBlock`, `fs/close`, any other).
fn read_file_touch(method: &str, params: &Value) -> Option<FileTouch> {
    let follow_symlinks = params
        .get("followSymlinks")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match method {
        "fs/writeFile" => {
            let path = path_of(params.get("path")?)?;
            Some(FileTouch::Writes(vec![resolved(&path, follow_symlinks)]))
        }
        "fs/open" => {
            let path = path_of(params.get("path")?)?;
            if params.get("mode").and_then(Value::as_str) == Some("replace") {
                Some(FileTouch::Writes(vec![resolved(&path, false)]))
            } else {
                Some(FileTouch::Reads(canonical_or_as_named(&path)))
            }
        }
        "fs/remove" => {
            let path = path_of(params.get("path")?)?;
            Some(FileTouch::Writes(files_under(&resolved(
                &path,
                follow_symlinks,
            ))))
        }
        "fs/copy" => {
            let source = path_of(params.get("sourcePath")?)?;
            let destination = resolved(&path_of(params.get("destinationPath")?)?, false);
            let written = files_under(&destination)
                .into_iter()
                .chain(
                    files_under(&source)
                        .into_iter()
                        .filter_map(|file| file.strip_prefix(&source).ok().map(Path::to_path_buf))
                        .map(|relative| destination.join(relative)),
                )
                .collect();
            Some(FileTouch::Writes(written))
        }
        "fs/readFile" => Some(FileTouch::Reads(canonical_or_as_named(&path_of(
            params.get("path")?,
        )?))),
        _ => None,
    }
}

/// Keeps the copy of each of `paths` for `session_id` through `edit_checkpoint`, in order;
/// answers `false` when the copies passed [`WRITE_COPY_BOUND`] and the write goes on uncovered.
async fn keep_copies(
    edit_checkpoint: &dyn EditCheckpoint,
    session_id: SessionId,
    paths: Vec<PathBuf>,
) -> bool {
    let copies = async {
        for path in paths {
            edit_checkpoint
                .keep_before_edit(EditCheckpointRequest {
                    session_id,
                    path,
                    tool_call_id: None,
                })
                .await;
        }
    };
    tokio::time::timeout(WRITE_COPY_BOUND, copies).await.is_ok()
}

// The path a request's `PathUri` names: a `file:` URL or an absolute path.
fn path_of(value: &Value) -> Option<PathBuf> {
    let text = value.as_str()?;
    if text.starts_with("file:") {
        return url::Url::parse(text).ok()?.to_file_path().ok();
    }
    Some(PathBuf::from(text))
}

// The file a write reaches: its link's target under its canonical path when it follows links,
// else the link itself under its folder's canonical path.
fn resolved(path: &Path, follow_symlinks: bool) -> PathBuf {
    if follow_symlinks {
        return canonical_or_as_named(path);
    }
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) => canonical_or_as_named(folder).join(name),
        _ => path.to_path_buf(),
    }
}

// `path`'s canonical form, or `path` as named where it does not resolve, as for a file to be made.
fn canonical_or_as_named(path: &Path) -> PathBuf {
    real_path(path).unwrap_or_else(|_absent| path.to_path_buf())
}

// Each regular file or link at or under `path`, walked when it is a folder; `path` alone when it
// is absent, so its copy records it as created.
fn files_under(path: &Path) -> Vec<PathBuf> {
    let Ok(metadata) = path.symlink_metadata() else {
        return vec![path.to_path_buf()];
    };
    if !metadata.is_dir() {
        return vec![path.to_path_buf()];
    }
    let mut files = Vec::new();
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                Ok(_file_or_link) => files.push(entry.path()),
                Err(_unreadable) => {}
            }
        }
    }
    files
}

impl CodexExecRelay {
    /// Takes the connection `connection`'s request `line` of method `method` when it touches a
    /// held file: a write from a session's conversation is held on a task of its own until its
    /// copies are kept, and a read of a path a write holds waits on one; answers whether it took
    /// the line, which the caller then forwards no further.
    pub(super) fn take_file_touch(
        &self,
        executor: &Arc<CodexExecutor>,
        connection: RelayConnectionId,
        method: &str,
        line: &str,
    ) -> bool {
        if !FILE_TOUCH_METHODS.contains(&method) {
            return false;
        }
        let Ok(request) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let Some(touch) = request
            .get("params")
            .and_then(|params| read_file_touch(method, params))
        else {
            return false;
        };
        let Some(relay) = self.me.upgrade() else {
            return false;
        };
        match touch {
            FileTouch::Writes(paths) => {
                let Some(session_id) = executor
                    .session_environment_of(connection)
                    .filter(|environment| environment.kind == SessionEnvironmentKind::Conversation)
                    .map(|conversation| conversation.session_id)
                else {
                    return false;
                };
                tokio::spawn(relay.forward_held_write(
                    Arc::clone(executor),
                    connection,
                    session_id,
                    paths,
                    line.to_owned(),
                ));
                true
            }
            FileTouch::Reads(path) => {
                if !self.write_holds.is_held(&path) {
                    return false;
                }
                let executor = Arc::clone(executor);
                let line = line.to_owned();
                tokio::spawn(async move {
                    let _read = relay.write_holds.wait_for_read(&path).await;
                    forward(&executor, line).await;
                });
                true
            }
        }
    }

    // Holds `line`, a write over `paths` from `session_id`'s conversation, until each path's copy
    // is kept or the bound passed, then forwards it while its paths are still held, so a read
    // behind it reaches the executor after it. A write past the connection's cap, or one whose
    // copies passed the bound, goes on uncovered; one whose connection went is never forwarded.
    async fn forward_held_write(
        self: Arc<Self>,
        executor: Arc<CodexExecutor>,
        connection: RelayConnectionId,
        session_id: SessionId,
        paths: Vec<PathBuf>,
        line: String,
    ) {
        let Some(held) = self.write_holds.hold(connection, &paths).await else {
            tracing::warn!(
                session_id = %session_id,
                "a Codex file write went on uncovered past its connection's held writes"
            );
            forward(&executor, line).await;
            return;
        };
        if let Some(edit_checkpoint) = self.dependencies.edit_checkpoint.port()
            && !keep_copies(&**edit_checkpoint, session_id, paths).await
        {
            tracing::warn!(
                session_id = %session_id,
                "a Codex file write went on uncovered once its copy passed its bound"
            );
        }
        if executor.session_environment_of(connection).is_none() {
            tracing::debug!("a Codex file write was dropped with its connection");
            return;
        }
        forward(&executor, line).await;
        drop(held);
    }
}
