//! Directory watches debounce bursts by path. Glob matching stays off the watcher callback
//! and the daemon's async executor.

use crate::engine::WorkflowEngine;
use crate::engine::files::FileObservation;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};

use crate::globs::{BATCH, Patterns, glob_path, matches};
use notify::{
    EventKind,
    event::{ModifyKind, RenameMode},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::trigger::WorkflowStartedBy;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::file_watch::wsl::EventWatch;
use sidekicks_workspace::working_folder::read_working_folder;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Definition, Worker, delivery::Occurrence};
use crate::engine::ports::PortError;

const QUIET: Duration = Duration::from_millis(250);

#[derive(Deserialize)]
struct Options {
    path: PathBuf,
    globs: Option<Patterns>,
    events: Option<Vec<Kind>>,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Add,
    Change,
    Unlink,
}

/// An armed native watch with a pending batch of relative paths.
pub(super) struct Watch {
    reader: AbortHandle,
    root: PathBuf,
    patterns: Vec<String>,
    events: Vec<Kind>,
    deadline: Option<Instant>,
    pending: BTreeMap<PathBuf, (Kind, FileObservation)>,
    active: Option<AbortHandle>,
}

/// A native notification tagged with the settings that installed the watch.
pub(super) struct Change {
    id: WorkflowDefinitionId,
    hash: String,
    event: std::io::Result<notify::Event>,
}

impl Watch {
    /// Validates both the path and the glob set before the switch can turn on.
    pub(super) async fn start(
        definition: &Definition,
        changes: mpsc::Sender<Change>,
        services: &super::TriggerServices,
        session: SessionId,
    ) -> Result<Self, String> {
        let options: Options = super::parameters(&definition.node.params)?;
        let id = definition.id;
        let hash = definition.hash.clone();
        let patterns = Patterns::list(options.globs, "**/*.md");
        let events = options
            .events
            .unwrap_or_else(|| vec![Kind::Add, Kind::Change]);
        if events.is_empty() || patterns.is_empty() {
            return Err("Choose at least one file pattern and event.".to_owned());
        }
        let patterns = tokio::task::spawn_blocking(move || {
            matches(&patterns, &[])?;
            Ok::<_, String>(patterns)
        })
        .await
        .map_err(|error| error.to_string())??;
        let path = FilesystemPath::new(options.path.to_string_lossy().into_owned())
            .map_err(|error| error.to_string())?;
        let requested = if sidekicks_workspace::wsl::native_place().is_some()
            && path.as_str().starts_with('/')
            && !path.as_str().starts_with("//")
        {
            services
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, PortError>(match read_working_folder(reader, &session)?.place {
                        Some(Place::Wsl(place)) => Some(place),
                        _ => None,
                    })
                })
                .await
                .map_err(|error| error.to_string())?
        } else {
            None
        };
        let (path, place) =
            sidekicks_workspace::wsl::locate(&services.spawner, &path, requested.as_ref())
                .await
                .map_err(|error| error.to_string())?;
        let mut watch = EventWatch::open(&services.spawner, place.as_ref(), path.as_str().into())
            .await
            .map_err(|error| error.to_string())?;
        let root = watch.root.clone();
        let reader = tokio::spawn(async move {
            loop {
                let event = watch.next_event().await;
                let failed = event.is_err();
                if changes
                    .send(Change {
                        id,
                        hash: hash.clone(),
                        event,
                    })
                    .await
                    .is_err()
                    || failed
                {
                    break;
                }
            }
        })
        .abort_handle();
        Ok(Self {
            reader,
            root,
            patterns,
            events,
            deadline: None,
            pending: BTreeMap::new(),
            active: None,
        })
    }

    fn observe(&mut self, event: notify::Event, engine: &WorkflowEngine) {
        for (index, path) in event.paths.into_iter().enumerate() {
            let kind = match event.kind {
                EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
                    Kind::Add
                }
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
                    Kind::Unlink
                }
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
                    if index == 0 {
                        Kind::Unlink
                    } else {
                        Kind::Add
                    }
                }
                EventKind::Modify(_) => Kind::Change,
                EventKind::Any | EventKind::Access(_) | EventKind::Other => continue,
            };
            if self.events.contains(&kind) && path.starts_with(&self.root) {
                if self.pending.len() >= BATCH && !self.pending.contains_key(&path) {
                    tracing::error!(root=%self.root.display(), "the workflow file watch filled its pending batch");
                    continue;
                }
                let observed = engine.observe_path(&path);
                let kind = if kind == Kind::Change
                    && matches!(self.pending.get(&path), Some((Kind::Add, _)))
                {
                    Kind::Add
                } else {
                    kind
                };
                self.pending.insert(path, (kind, observed));
                self.deadline = Some(if self.pending.len() >= BATCH {
                    Instant::now()
                } else {
                    Instant::now() + QUIET
                });
            }
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.deadline.filter(|_| self.active.is_none())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.reader.abort();
        if let Some(active) = self.active.take() {
            active.abort();
        }
    }
}

/// One in-flight comparison per watch. The worker still owns the decision to deliver it.
pub(super) type Comparison = Result<Option<Occurrence>, PortError>;

async fn compare(
    engine: Arc<WorkflowEngine>,
    pending: BTreeMap<PathBuf, (Kind, FileObservation)>,
    root: PathBuf,
    patterns: Vec<String>,
) -> Comparison {
    let at = WireInstant::now();
    let selected = tokio::task::spawn_blocking(move || {
        let paths = pending
            .keys()
            .map(|path| {
                glob_path(
                    path.strip_prefix(&root)
                        .expect("only paths under the watched root enter a batch"),
                )
            })
            .collect::<Vec<_>>();
        let mask = matches(&patterns, &paths)?;
        Ok::<_, String>(
            pending
                .into_iter()
                .zip(mask)
                .filter_map(|(entry, keep)| keep.then_some(entry))
                .collect::<Vec<_>>(),
        )
    })
    .await??;
    if selected.is_empty() {
        return Ok(None);
    }
    let (files, observations): (Vec<_>, Vec<_>) = selected
        .into_iter()
        .map(|(path, (event, observed))| {
            (
                json!({"path":path.to_string_lossy(),"event":event}),
                observed,
            )
        })
        .unzip();
    let mut fire = Occurrence::new(at, json!({"files": files}), WorkflowStartedBy::FileEvent {});
    fire.chain = engine.file_chain(observations).await?;
    Ok(Some(fire))
}

/// Waits for the next quiet batch, or for another source to interrupt the wait.
pub(super) async fn debounce(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl Worker {
    /// The earliest end of a watched folder’s quiet period.
    pub(super) fn file_deadline(&self) -> Option<Instant> {
        self.armed
            .values()
            .filter_map(|armed| armed.watch.as_ref()?.deadline())
            .min()
    }

    /// Coalesces notifications from the watch that is still active.
    pub(super) async fn observe(&mut self, change: Change) {
        if let Some(armed) = self.armed.get_mut(&change.id)
            && change.hash == armed.definition.hash
            && let Some(watch) = &mut armed.watch
        {
            match change.event {
                Ok(event) => watch.observe(event, &self.services.engine),
                Err(error) => {
                    tracing::warn!(id=%change.id,%error,"a workflow file watch failed, reopening it");
                    match Watch::start(
                        &armed.definition,
                        self.changes.clone(),
                        &self.services,
                        armed.session,
                    )
                    .await
                    {
                        Ok(replacement) => *watch = replacement,
                        Err(error) => {
                            tracing::error!(id=%change.id,%error,"the workflow file watch could not be reopened");
                            self.disable(change.id).await;
                            self.refresh_starts().await;
                        }
                    }
                }
            }
        }
    }

    /// Runs the potentially long checkout comparison separately from the serial trigger worker.
    pub(super) fn compare_paths(&mut self, tasks: &mut JoinSet<Comparison>) {
        for watch in self
            .armed
            .values_mut()
            .filter_map(|armed| armed.watch.as_mut())
        {
            if watch
                .deadline()
                .is_some_and(|deadline| deadline <= Instant::now())
            {
                watch.deadline = None;
                watch.active = Some(tasks.spawn(compare(
                    Arc::clone(&self.services.engine),
                    std::mem::take(&mut watch.pending),
                    watch.root.clone(),
                    watch.patterns.clone(),
                )));
            }
        }
    }

    /// Pairs a result with its exact watch so a disarm or replacement drops any late result.
    pub(super) async fn deliver_paths(&mut self, result: Result<(Id, Comparison), JoinError>) {
        let (task, outcome) = match result {
            Ok(done) => done,
            Err(error) if error.is_cancelled() => return,
            Err(error) => (error.id(), Err(error.into())),
        };
        let Some((id, armed)) = self.armed.iter_mut().find(|(_, armed)| {
            armed
                .watch
                .as_ref()
                .and_then(|watch| watch.active.as_ref())
                .is_some_and(|active| active.id() == task)
        }) else {
            return;
        };
        armed
            .watch
            .as_mut()
            .expect("the completing watch is armed")
            .active = None;
        let delivered = match outcome {
            Ok(Some(fire)) => armed.deliver(&self.services, fire, false).await.map(drop),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = delivered {
            tracing::error!(%error,%id,"a file change could not start its workflow");
        }
    }
}
