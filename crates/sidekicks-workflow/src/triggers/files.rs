//! Directory watches debounce bursts by path. Glob matching stays off the watcher callback
//! and the daemon's async executor.

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::EventKind;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::trigger::WorkflowStartedBy;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::Spawner;
use sidekicks_workspace::file_watch::wsl::EventWatch;
use sidekicks_workspace::trust_envelope::{linux_suffix, same_location};
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};
use tokio::time::Instant;

use super::delivery::Occurrence;
use super::paused::QueuedFire;
use super::{Armed, Definition, RETRY_AFTER, Source, TriggerServices, Worker, unarmable};
use crate::engine::WorkflowEngine;
use crate::engine::files::FileObservation;
use crate::engine::ports::PortError;
use crate::globs::{BATCH, Patterns, glob_path, matches};

const QUIET: Duration = Duration::from_millis(250);
// The glob runtime's input limit is independent of the number of paths in one burst.
const PENDING_PATHS: usize = 16_384;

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
    capacity: Arc<Semaphore>,
    patterns: Vec<String>,
    deadline: watch::Receiver<Instant>,
    pending: BTreeMap<OsString, Observation>,
    pending_slots: usize,
    batch: Batch,
}

/// Later changes accumulate in the watch while one comparison or queue write is outstanding.
enum Batch {
    Idle,
    Comparing(AbortHandle),
    Ready(Box<QueuedFire>),
}

/// The actual reader distinguishes even a re-enabled watch with identical settings.
pub(super) struct Change {
    id: WorkflowDefinitionId,
    reader: Id,
    path: OsString,
    observation: Observation,
}

struct Observation {
    kind: Kind,
    relative: String,
    writer: FileObservation,
    // A repeated path keeps another slot only when it adds a distinct writer.
    slots: OwnedSemaphorePermit,
}

impl Watch {
    /// Validates both the path and the glob set before the switch can turn on.
    pub(super) async fn start(
        definition: &Definition,
        changes: mpsc::Sender<Change>,
        services: &TriggerServices,
        placement: &crate::engine::WorkflowPlacement,
        recovering: bool,
    ) -> Result<Self, HandlerError> {
        let options: Options = super::parameters(&definition.node.params).map_err(unarmable)?;
        let id = definition.id;
        let patterns = Patterns::list(options.globs, "**/*.md");
        let events = options
            .events
            .unwrap_or_else(|| vec![Kind::Add, Kind::Change]);
        if events.is_empty() || patterns.is_empty() {
            return Err(unarmable("Choose at least one file pattern and event."));
        }
        let patterns = tokio::task::spawn_blocking(move || {
            matches(&patterns, &[])?;
            Ok::<_, String>(patterns)
        })
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?
        .map_err(unarmable)?;
        let path = FilesystemPath::new(options.path.to_string_lossy().into_owned())
            .map_err(|error| unarmable(error.to_string()))?;
        let requested = if sidekicks_workspace::wsl::native_place().is_some()
            && path.as_str().starts_with('/')
            && !path.as_str().starts_with("//")
        {
            match placement.place.as_ref() {
                Some(Place::Wsl(place)) => Some(place),
                _ => None,
            }
        } else {
            None
        };
        // A caller turning the switch on needs the reason immediately. Recovery
        // leaves the saved switch and accepted starts intact while a host is away.
        let unavailable = |reason: String| {
            if recovering {
                HandlerError::Internal(reason.into())
            } else {
                unarmable(reason)
            }
        };
        let spawner = services.spawner.clone();
        let (path, place) = sidekicks_workspace::wsl::locate(&spawner, &path, requested)
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        let path = PathBuf::from(path.as_str());
        let mut watch = EventWatch::open(&spawner, place.as_ref(), path.clone())
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        let guest = distribution_place(place.as_ref()).is_some();
        let engine = Arc::clone(&services.engine);
        let capacity = Arc::new(Semaphore::new(PENDING_PATHS));
        let slots = Arc::clone(&capacity);
        let (activity, deadline) = watch::channel(Instant::now());
        let reader = tokio::spawn(async move {
            // Only this watch waits when its batch fills. Keep draining the
            // shared worker so it can dispatch the comparison and other watches.
            let reader = tokio::task::id();
            loop {
                match watch.next_event().await {
                    Ok(event) => {
                        let kind = match event.kind {
                            EventKind::Create(_) => Kind::Add,
                            EventKind::Remove(_) => Kind::Unlink,
                            EventKind::Modify(_) => Kind::Change,
                            EventKind::Any | EventKind::Access(_) | EventKind::Other => continue,
                        };
                        if !events.contains(&kind) {
                            continue;
                        }
                        for path in event.paths {
                            // Windows Path components would split a literal guest backslash.
                            let relative = if guest {
                                path.to_str()
                                    .zip(watch.root.to_str())
                                    .and_then(|(path, root)| linux_suffix(path, root))
                                    .map(|suffix| suffix.trim_start_matches('/').to_owned())
                            } else {
                                path.strip_prefix(&watch.root).ok().map(glob_path)
                            };
                            let Some(relative) = relative else {
                                continue;
                            };
                            // The next observation can arrive when every slot is in the
                            // worker's batch. Extend its quiet period before waiting for space.
                            activity.send_replace(Instant::now() + QUIET);
                            let writer = engine.observe_path(place.as_ref(), &path);
                            let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
                                return;
                            };
                            let observation = Observation {
                                kind,
                                relative,
                                writer,
                                slots: slot,
                            };
                            let change = Change {
                                id,
                                reader,
                                path: path.into_os_string(),
                                observation,
                            };
                            if changes.send(change).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            %id, error = &error as &(dyn Error + 'static),
                            "a workflow file watch lost its connection"
                        );
                        let original = watch.root.clone();
                        drop(watch);
                        watch = loop {
                            tokio::time::sleep(RETRY_AFTER).await;
                            match EventWatch::open(&spawner, place.as_ref(), path.clone()).await {
                                Ok(next)
                                    if same_location(place.as_ref(), &next.root, &original) =>
                                {
                                    break next;
                                }
                                Ok(_) => tracing::warn!(%id, "the watched directory changed"),
                                Err(error) => tracing::warn!(
                                    %id, error = &error as &(dyn Error + 'static),
                                    "the watched directory is unavailable"
                                ),
                            }
                        };
                    }
                }
            }
        })
        .abort_handle();
        Ok(Self {
            reader,
            capacity,
            patterns,
            deadline,
            pending: BTreeMap::new(),
            pending_slots: 0,
            batch: Batch::Idle,
        })
    }

    fn observe(&mut self, path: OsString, change: Observation) {
        if let Some(previous) = self.pending.get_mut(&path) {
            if change.kind != Kind::Change || previous.kind != Kind::Add {
                previous.kind = change.kind;
            }
            if !previous.writer.merge(change.writer) {
                return;
            }
            previous.slots.merge(change.slots);
        } else {
            self.pending.insert(path, change);
        }
        self.pending_slots += 1;
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.reader.abort();
        if let Batch::Comparing(active) = &self.batch {
            active.abort();
        }
    }
}

/// One in-flight comparison per watch. The worker still owns the decision to deliver it.
pub(super) type Comparison = Result<Option<Occurrence>, PortError>;

async fn compare(
    id: WorkflowDefinitionId,
    engine: Arc<WorkflowEngine>,
    spawner: Spawner,
    pending: BTreeMap<OsString, Observation>,
    patterns: Vec<String>,
) -> Comparison {
    let at = WireInstant::now();
    // Release the reader's slots before comparing. Keep the exact writer
    // observations and the original burst time across matcher retries.
    let entries = pending
        .into_iter()
        .map(|(path, change)| (path, change.relative, change.kind, change.writer))
        .collect::<Vec<_>>();
    let mut mask = vec![false; entries.len()];
    let mut remaining = (0..entries.len())
        .step_by(BATCH)
        .map(|start| (start, (start + BATCH).min(entries.len())))
        .rev()
        .collect::<Vec<_>>();
    let mut batch = (entries, patterns);
    let mut failed = Vec::new();
    let mut retrying = false;
    while let Some((start, end)) = remaining.pop() {
        let outcome;
        (batch, outcome) = tokio::task::spawn_blocking(move || {
            let (entries, patterns) = &batch;
            let paths = entries[start..end]
                .iter()
                .map(|(_, relative, _, _)| relative.clone())
                .collect::<Vec<_>>();
            let result = matches(patterns, &paths);
            (batch, result)
        })
        .await?;
        match outcome {
            Ok(matched) => {
                if matched.len() != end - start {
                    return Err("the file matcher returned an incomplete result".into());
                }
                mask[start..end].copy_from_slice(&matched);
            }
            Err(_) if end - start > 1 => {
                let middle = usize::midpoint(start, end);
                remaining.push((middle, end));
                remaining.push((start, middle));
            }
            Err(_) if !retrying => failed.push((start, end)),
            Err(reason) => {
                tracing::error!(
                    %id, path = %Path::new(&batch.0[start].0).display(), %reason,
                    "could not match this file after retrying, continuing with the other paths"
                );
            }
        }
        if remaining.is_empty() && !failed.is_empty() {
            tracing::warn!(%id, count = failed.len(), "retrying workflow file comparisons");
            tokio::time::sleep(RETRY_AFTER).await;
            retrying = true;
            remaining = std::mem::take(&mut failed);
        }
    }
    let (entries, _) = batch;
    let selected = entries
        .into_iter()
        .zip(mask)
        .filter_map(|(entry, keep)| keep.then_some(entry))
        .collect::<Vec<_>>();
    if selected.is_empty() {
        return Ok(None);
    }
    let (files, observations): (Vec<_>, Vec<_>) = selected
        .into_iter()
        .map(|(path, _, event, observed)| {
            (
                json!({"path":path.to_string_lossy(),"event":event}),
                observed,
            )
        })
        .unzip();
    // Keep the original writer candidates even after the short attribution window.
    let (chain, stale) = loop {
        match engine.file_chain(&spawner, &observations).await {
            Ok(chain) => break chain,
            Err(error) => {
                tracing::warn!(
                    error = error.as_ref() as &(dyn Error + 'static),
                    "could not identify the workflow that changed a file"
                );
                tokio::time::sleep(RETRY_AFTER).await;
            }
        }
    };
    let files = files
        .into_iter()
        .enumerate()
        .filter_map(|(index, file)| (!stale.contains(&index)).then_some(file))
        .collect::<Vec<_>>();
    if files.is_empty() {
        return Ok(None);
    }
    let mut fire = Occurrence::new(at, json!({"files": files}), WorkflowStartedBy::FileEvent {});
    fire.chain = chain;
    Ok(Some(fire))
}

/// Waits for the next quiet batch, or for another source to interrupt the wait.
pub(super) async fn debounce(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl Armed {
    fn file_deadline(&self) -> Option<Instant> {
        match &self.source {
            Source::Files(watch)
                if matches!(watch.batch, Batch::Idle)
                    && self.definition.waiting.is_none()
                    && !watch.pending.is_empty()
                    // No accepted observation for this watch is still in the shared inbox.
                    && watch.capacity.available_permits() + watch.pending_slots == PENDING_PATHS =>
            {
                Some(*watch.deadline.borrow())
            }
            Source::Direct | Source::Schedule(_) | Source::Files(_) | Source::Events(_) => None,
        }
    }

    /// Keep the bounded batch until its queue write commits or this watch changes.
    pub(super) async fn stage_files(
        &mut self,
        services: &TriggerServices,
    ) -> Result<(), PortError> {
        let Source::Files(watch) = &self.source else {
            return Ok(());
        };
        let Batch::Ready(queued) = &watch.batch else {
            return Ok(());
        };
        if queued.matches(self) {
            let fire = queued.fire.clone();
            self.deliver(services, fire, None).await?;
        }
        self.finish_batch(Batch::Idle);
        Ok(())
    }

    fn finish_batch(&mut self, batch: Batch) {
        if let Source::Files(watch) = &mut self.source {
            watch.batch = batch;
        }
    }
}

impl Worker {
    /// The earliest end of a watched folder’s quiet period.
    pub(super) fn file_deadline(&self) -> Option<Instant> {
        self.armed.values().filter_map(Armed::file_deadline).min()
    }

    /// Coalesces notifications from the watch that is still active.
    pub(super) fn observe(&mut self, change: Change) {
        if let Some(armed) = self.armed.get_mut(&change.id)
            && let Source::Files(watch) = &mut armed.source
            && change.reader == watch.reader.id()
        {
            watch.observe(change.path, change.observation);
        }
    }

    /// Runs the potentially long checkout comparison separately from the serial trigger worker.
    pub(super) fn compare_paths(&mut self, tasks: &mut JoinSet<Comparison>) {
        let now = Instant::now();
        for armed in self.armed.values_mut() {
            if armed
                .file_deadline()
                .is_some_and(|deadline| deadline <= now)
                && let Source::Files(watch) = &mut armed.source
            {
                watch.pending_slots = 0;
                watch.batch = Batch::Comparing(tasks.spawn(compare(
                    armed.definition.id,
                    Arc::clone(&self.services.engine),
                    self.services.spawner.clone(),
                    std::mem::take(&mut watch.pending),
                    watch.patterns.clone(),
                )));
            }
        }
    }

    /// Pairs a result with its exact watch so a disarm or replacement drops any late result.
    pub(super) fn deliver_paths(&mut self, result: Result<(Id, Comparison), JoinError>) {
        let (task, outcome) = match result {
            Ok(done) => done,
            Err(error) if error.is_cancelled() => return,
            Err(error) => (error.id(), Err(error.into())),
        };
        for (id, armed) in &mut self.armed {
            let Source::Files(watch) = &armed.source else {
                continue;
            };
            if !matches!(&watch.batch, Batch::Comparing(active) if active.id() == task) {
                continue;
            }
            let batch = match outcome {
                Ok(Some(fire)) => {
                    self.events.notify_one();
                    Batch::Ready(Box::new(armed.queued(fire)))
                }
                Ok(None) => Batch::Idle,
                Err(error) => {
                    tracing::error!(
                        %id, error = error.as_ref() as &(dyn Error + 'static),
                        "a file batch could not be compared"
                    );
                    Batch::Idle
                }
            };
            armed.finish_batch(batch);
            break;
        }
    }
}
