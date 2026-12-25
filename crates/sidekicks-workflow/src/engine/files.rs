//! File-trigger attribution over just the running commands and the last second of captured writes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunChainPlace;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::json_list_value;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::command_capture::TreeChange;
use sidekicks_workspace::trust_envelope::{checkout_path, is_contained_at};
use tokio::sync::watch;
use tokio::time::Instant;

use super::WorkflowEngine;
use super::ports::PortError;

const RETENTION: Duration = Duration::from_secs(1);

// A child agent can itself have children. Walk from each actual writer to its workflow step,
// then order the candidate chains by the count on their first runs.
const CANDIDATES: &str = "WITH RECURSIVE owners(writer, id) AS (
    SELECT value, value FROM json_each(?1)
    UNION
    SELECT owners.writer, agent.parent_run_id FROM owners
      JOIN runs AS agent ON agent.run_id = owners.id WHERE agent.parent_run_id IS NOT NULL
  )
  SELECT owners.writer, root.id, writer.chain_from_error
    FROM owners JOIN workflow_runs AS writer ON writer.id = owners.id
    JOIN workflow_runs AS root ON root.id = writer.chain_root_run_id
   ORDER BY root.chain_run_count DESC, root.id, writer.chain_from_error DESC";

/// Shared by the workflow executor and the edit and command checkpointers.
#[derive(Clone, Default)]
pub struct WorkflowFileWrites(Arc<Mutex<Writes>>);

#[derive(Default)]
struct Writes {
    writer: Weak<DatabaseWriter>,
    running: Vec<Arc<Command>>,
    recent: VecDeque<(Instant, Arc<Command>)>,
}

struct Command {
    writer: String,
    // A direct edit names its exact path. A process also owns events outside its checkout.
    source: Source,
    changed: watch::Receiver<Option<Comparison>>,
}

enum Source {
    Edit,
    Process {
        checkout: Option<(Option<Place>, PathBuf)>,
    },
}

enum Comparison {
    Changed(HashSet<OsString>),
    Unrun,
    Uncovered,
}

/// One command's outstanding comparison. Dropping it wakes watchers even if a capture failed.
pub struct CommandWrites {
    writes: WorkflowFileWrites,
    command: Arc<Command>,
    changed: watch::Sender<Option<Comparison>>,
}

impl WorkflowFileWrites {
    /// Records the exact target, including another edit of an already checkpointed path.
    pub async fn agent_edit(&self, run_id: RunId, path: PathBuf) -> Result<(), PortError> {
        self.record(run_id.to_string(), path.clone());
        self.save(&run_id.to_string(), None, &[path]).await
    }

    /// Links the checkpointers to the workflow tables when the engine opens.
    pub(super) fn bind(&self, writer: &Arc<DatabaseWriter>) {
        lock(&self.0).writer = Arc::downgrade(writer);
    }

    /// Keeps Review's marks past expiry of the transient file-trigger window.
    pub(crate) async fn save(
        &self,
        run: &str,
        node: Option<&WorkflowNodeId>,
        paths: &[PathBuf],
    ) -> Result<(), PortError> {
        let writer = lock(&self.0).writer.upgrade();
        if let Some(writer) = writer {
            crate::runs::files::record_step_files(&writer, run, node, paths).await?;
        }
        Ok(())
    }

    /// Opens the window for a command of an agent or one of its children.
    pub fn agent_command(
        &self,
        run_id: RunId,
        place: Option<Place>,
        checkout: PathBuf,
    ) -> CommandWrites {
        self.begin(run_id.to_string(), Some((place, checkout)))
    }

    /// Registers a write made directly by the step.
    pub(crate) fn step_edit(&self, run_id: WorkflowRunId, path: &Path) {
        self.record(run_id.to_string(), path.to_owned());
    }

    fn record(&self, writer: String, path: PathBuf) {
        let paths = HashSet::from([path.into_os_string()]);
        let (_, changed) = watch::channel(Some(Comparison::Changed(paths)));
        self.remember(Arc::new(Command {
            writer,
            source: Source::Edit,
            changed,
        }));
    }

    /// Opens a window for a daemon-launched process or a tool call.
    pub fn step_process(
        &self,
        run_id: WorkflowRunId,
        checkout: Option<(Option<Place>, PathBuf)>,
    ) -> CommandWrites {
        self.begin(run_id.to_string(), checkout)
    }

    fn begin(&self, writer: String, checkout: Option<(Option<Place>, PathBuf)>) -> CommandWrites {
        let (changed, receiver) = watch::channel(None);
        let command = Arc::new(Command {
            writer,
            source: Source::Process { checkout },
            changed: receiver,
        });
        lock(&self.0).running.push(Arc::clone(&command));
        CommandWrites {
            writes: self.clone(),
            command,
            changed,
        }
    }

    fn remember(&self, command: Arc<Command>) {
        let mut writes = lock(&self.0);
        if matches!(command.source, Source::Process { .. }) {
            writes.running.retain(|open| !Arc::ptr_eq(open, &command));
        }
        let start_timer = writes.recent.is_empty();
        writes
            .recent
            .push_back((Instant::now() + RETENTION, command));
        if start_timer {
            let entries = Arc::clone(&self.0);
            tokio::spawn(async move {
                loop {
                    let deadline = {
                        let mut writes = lock(&entries);
                        let now = Instant::now();
                        while writes.recent.front().is_some_and(|(end, _)| *end <= now) {
                            writes.recent.pop_front();
                        }
                        let Some((end, _)) = writes.recent.front() else {
                            break;
                        };
                        *end
                    };
                    tokio::time::sleep_until(deadline).await;
                }
            });
        }
    }

    fn candidates(&self, path: &Path) -> Vec<Arc<Command>> {
        let writes = lock(&self.0);
        let now = Instant::now();
        writes
            .recent
            .iter()
            .filter(|(end, command)| *end > now && command.matches(path).unwrap_or(false))
            .map(|(_, command)| command)
            .chain(&writes.running)
            .cloned()
            .collect()
    }
}

impl CommandWrites {
    /// The process never started. A notification that reached the watcher during setup is unrelated.
    pub fn unrun(&self) {
        self.changed.send_replace(Some(Comparison::Unrun));
        self.writes.remember(Arc::clone(&self.command));
    }

    /// Releases in-checkout events with the paths in the two-tree comparison.
    pub async fn finish(
        &self,
        changes: &[TreeChange],
        node: Option<&WorkflowNodeId>,
    ) -> Result<(), PortError> {
        let Source::Process {
            checkout: Some((place, root)),
        } = &self.command.source
        else {
            return Err("The command's checkout is unavailable.".into());
        };
        let paths = changes
            .iter()
            .map(|change| {
                checkout_path(place.as_ref(), root, change.path())
                    .ok_or("The command's changed file name is unreadable.")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let names = paths
            .iter()
            .map(|path| path.as_os_str().to_owned())
            .collect();
        self.changed.send_replace(Some(Comparison::Changed(names)));
        // Start the one-second interval at capture, before persisting marks or repacking.
        self.writes.remember(Arc::clone(&self.command));
        self.writes.save(&self.command.writer, node, &paths).await
    }
}

impl Drop for CommandWrites {
    fn drop(&mut self) {
        if self.changed.borrow().is_none() {
            // A failed comparison cannot prove an observed path was unrelated.
            self.changed.send_replace(Some(Comparison::Uncovered));
            self.writes.remember(Arc::clone(&self.command));
        }
    }
}

impl Command {
    fn matches(&self, path: &Path) -> Option<bool> {
        let changed = self.changed.borrow();
        if matches!(changed.as_ref(), Some(Comparison::Unrun)) {
            return Some(false);
        }
        if let Source::Process { checkout } = &self.source
            && checkout
                .as_ref()
                .is_none_or(|(place, root)| !is_contained_at(place.as_ref(), path, root))
        {
            return Some(true);
        }
        changed.as_ref().map(|comparison| match comparison {
            Comparison::Changed(paths) => paths.contains(path.as_os_str()),
            Comparison::Uncovered => true,
            Comparison::Unrun => false,
        })
    }
}

/// Possible writers captured when the event reached the watcher, before its debounce or
/// a slower comparison for an earlier batch.
pub(crate) struct FileObservation {
    path: PathBuf,
    commands: Vec<Arc<Command>>,
}

impl WorkflowEngine {
    /// Keeps the batch's candidates past expiry of the one-second cache.
    pub(crate) fn observe_path(&self, path: &Path) -> FileObservation {
        let path = path.to_owned();
        FileObservation {
            commands: self.file_writes.candidates(&path),
            path,
        }
    }

    /// A watcher delivers one debounced batch. An active process delays only paths in its own
    /// checkout and only if it could beat the best matching chain.
    pub(crate) async fn file_chain(
        &self,
        paths: Vec<FileObservation>,
    ) -> Result<WorkflowRunChainPlace, PortError> {
        let mut by_writer = HashMap::<String, Vec<(usize, Arc<Command>)>>::new();
        for (index, event) in paths.iter().enumerate() {
            for command in &event.commands {
                by_writer
                    .entry(command.writer.clone())
                    .or_default()
                    .push((index, Arc::clone(command)));
            }
        }
        if by_writer.is_empty() {
            return Ok(WorkflowRunChainPlace::Starts {});
        }
        let writers = json_list_value(&by_writer.keys().collect::<Vec<_>>());
        let candidates = self
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(CANDIDATES)?;
                let candidates = statement
                    .query_map([writers], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            WorkflowRunChainPlace::Joins {
                                chain_root_run_id: text_column(row, 1, |text| {
                                    WorkflowRunId::new(&text)
                                })?,
                                is_from_error: row.get(2)?,
                            },
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, PortError>(candidates)
            })
            .await?;
        for (writer, chain) in candidates {
            let Some(matching) = by_writer.remove(&writer) else {
                continue;
            };
            for (index, command) in &matching {
                if command.matches(&paths[*index].path) == Some(true) {
                    return Ok(chain);
                }
            }
            for (index, command) in matching {
                let path = &paths[index].path;
                let mut changes = command.changed.clone();
                while changes.borrow_and_update().is_none() {
                    changes.changed().await?;
                }
                if command.matches(path) == Some(true) {
                    return Ok(chain);
                }
            }
        }
        Ok(WorkflowRunChainPlace::Starts {})
    }
}
