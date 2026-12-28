//! File-trigger attribution over just the running commands and the last second of captured writes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunChainPlace;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::DriveMounts;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::json_list_value;
use sidekicks_store::database::stored_column::optional_text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::git::turn_snapshot::command_capture::TreeChange;
use sidekicks_workspace::trust_envelope::{checkout_path, is_contained_at, same_location};
use sidekicks_workspace::wsl::{distribution_place, drive_mounts};
use tokio::sync::watch;
use tokio::time::Instant;

use super::WorkflowEngine;
use super::ports::PortError;
use crate::runs::ownership::workflow_owners_sql;

const RETENTION: Duration = Duration::from_secs(1);

static CANDIDATES: LazyLock<String> = LazyLock::new(|| {
    // Direct steps name their workflow's session. Agent ids acquire one on the first hop.
    let owners = workflow_owners_sql("SELECT key, value, key FROM json_each(?1)");
    format!(
        "WITH RECURSIVE {owners}
         SELECT origins.origin, root.id, owners.chain_from_error
           FROM origins LEFT JOIN owners ON owners.origin = origins.origin
           LEFT JOIN workflow_runs AS root ON root.id = owners.chain_root_run_id
          WHERE origins.session_id IS NOT NULL OR owners.id IS NOT NULL
             OR EXISTS (SELECT 1 FROM lost_owners WHERE origin = origins.origin)
          ORDER BY root.chain_run_count DESC, root.id"
    )
});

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
    workflow_session: Option<SessionId>,
    place: Option<Place>,
    // A direct edit names its exact path. A process also owns events outside its checkout.
    source: Source,
    changed: watch::Receiver<Option<Comparison>>,
}

/// An edit's disk identity while the distribution is still running. A successful
/// lookup can also establish that this guest path has no Windows alias.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct GuestEdit {
    windows: Option<PathBuf>,
}

impl GuestEdit {
    /// Resolve just this destination, retaining no other distribution paths.
    pub(crate) fn resolve(mounts: &DriveMounts, path: &Path) -> Self {
        Self {
            windows: mounts
                .windows_path(path)
                .filter(|alias| alias.to_str().is_some()),
        }
    }
}

/// Keep the spelling used by Review together with the optional guest observation.
pub(crate) struct EditTarget {
    /// Exact path spelling recorded for review.
    pub(crate) path: PathBuf,
    /// Disk identity observed while the distribution was running.
    pub(crate) guest: Option<GuestEdit>,
}

enum Source {
    Edit(EditTarget),
    Process { checkout: Option<PathBuf> },
}

enum Comparison {
    Running,
    Changed(HashSet<OsString>),
    Written,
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
    /// Keep the exact path in flight through capture and the tool's receipt.
    pub fn agent_edit(
        &self,
        run_id: RunId,
        place: Option<Place>,
        path: PathBuf,
        mounts: Option<&DriveMounts>,
    ) -> CommandWrites {
        let guest = mounts.map(|mounts| GuestEdit::resolve(mounts, &path));
        self.begin(
            run_id.to_string(),
            None,
            place,
            Source::Edit(EditTarget { path, guest }),
        )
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

    /// Opens a trigger window even if the workflow's agent has no checkout for a comparison.
    pub fn agent_command(
        &self,
        run_id: RunId,
        place: Option<Place>,
        checkout: Option<PathBuf>,
    ) -> CommandWrites {
        self.begin(
            run_id.to_string(),
            None,
            place,
            Source::Process { checkout },
        )
    }

    /// Watches only the approved destination while the replacement is in flight.
    pub(crate) fn step_edit<'step>(
        &self,
        session: SessionId,
        run_id: WorkflowRunId,
        place: Option<Place>,
        target: EditTarget,
        confirmed: &'step Mutex<Vec<PathBuf>>,
    ) -> impl FnOnce(bool) + 'step {
        let path = target.path.clone();
        let write = self.begin(
            run_id.to_string(),
            Some(session),
            place,
            Source::Edit(target),
        );
        move |written| {
            if written {
                write.written();
                lock(confirmed).push(path);
            } else {
                write.unrun();
            }
        }
    }

    /// Opens a window for a daemon-launched process or a tool call.
    pub fn step_process(
        &self,
        session: SessionId,
        run_id: WorkflowRunId,
        place: Option<Place>,
        checkout: Option<PathBuf>,
    ) -> CommandWrites {
        self.begin(
            run_id.to_string(),
            Some(session),
            place,
            Source::Process { checkout },
        )
    }

    fn begin(
        &self,
        writer: String,
        workflow_session: Option<SessionId>,
        place: Option<Place>,
        source: Source,
    ) -> CommandWrites {
        let (changed, receiver) = watch::channel(None);
        let command = Arc::new(Command {
            writer,
            workflow_session,
            place,
            source,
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
        writes.running.retain(|open| !Arc::ptr_eq(open, &command));
        if matches!(*command.changed.borrow(), Some(Comparison::Unrun)) {
            return;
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

    fn candidates(&self, place: Option<&Place>, path: &Path) -> Vec<Arc<Command>> {
        let writes = lock(&self.0);
        let now = Instant::now();
        writes
            .recent
            .iter()
            .filter(|(end, _)| *end > now)
            .map(|(_, command)| command)
            .chain(&writes.running)
            .filter(|command| {
                let guest = distribution_place(command.place.as_ref());
                if guest.is_some() && matches!(place, Some(Place::Windows(_))) {
                    return command.matches_drive(path, None) != Some(false);
                }
                guest == distribution_place(place) && command.matches(path, None) != Some(false)
            })
            .cloned()
            .collect()
    }
}

impl CommandWrites {
    /// A checkout-free agent command has started. Notifications collected while the
    /// provider decided whether to let it run can now be attributed.
    pub fn command_began(&self) {
        self.changed.send_replace(Some(Comparison::Running));
    }

    /// Releases pending observations after the exact file replacement succeeded.
    fn written(&self) {
        self.changed.send_replace(Some(Comparison::Written));
        self.writes.remember(Arc::clone(&self.command));
    }

    /// Saves a confirmed provider edit for Review. Fails if its mark cannot be stored.
    pub async fn finish_edit(self) -> Result<(), PortError> {
        let Source::Edit(EditTarget { path, .. }) = &self.command.source else {
            return Err("The edit's destination is unavailable.".into());
        };
        self.written();
        self.writes
            .save(&self.command.writer, None, std::slice::from_ref(path))
            .await
    }

    /// A known non-write cannot own a notification that reached the watcher during setup.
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
            checkout: Some(root),
        } = &self.command.source
        else {
            return Err("The command's checkout is unavailable.".into());
        };
        let paths = changes
            .iter()
            .map(|change| {
                checkout_path(self.command.place.as_ref(), root, change.path())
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
        if matches!(*self.changed.borrow(), None | Some(Comparison::Running)) {
            // A lost receipt can follow a committed write. Keep only trigger evidence,
            // never a Review mark. An edit remains restricted to its exact destination.
            self.changed.send_replace(Some(Comparison::Uncovered));
            self.writes.remember(Arc::clone(&self.command));
        }
    }
}

impl Command {
    fn guest_edit(&self) -> Option<&GuestEdit> {
        match &self.source {
            Source::Edit(target) => target.guest.as_ref(),
            Source::Process { .. } => None,
        }
    }

    // Use the alias admitted before the write even if a guest stopped or its
    // mounts changed. Only processes and unresolved edits need a later lookup.
    fn matches_drive(&self, path: &Path, mounts: Option<&DriveMounts>) -> Option<bool> {
        if let Some(guest) = self.guest_edit() {
            if !guest
                .windows
                .as_ref()
                .is_some_and(|alias| same_location(None, alias, path))
            {
                return Some(false);
            }
            return self
                .changed
                .borrow()
                .as_ref()
                .map(|change| !matches!(change, Comparison::Unrun));
        }
        self.matches(path, Some(mounts?))
    }

    fn matches(&self, path: &Path, drives: Option<&DriveMounts>) -> Option<bool> {
        let changed = self.changed.borrow();
        if matches!(changed.as_ref(), Some(Comparison::Unrun)) {
            return Some(false);
        }
        let same_target = |target: &Path| match drives {
            Some(mounts) => mounts
                .windows_path(target)
                .is_some_and(|alias| same_location(None, &alias, path)),
            None => same_location(self.place.as_ref(), target, path),
        };
        match &self.source {
            Source::Edit(target) if !same_target(&target.path) => return Some(false),
            Source::Process { checkout } => {
                if drives.is_some_and(|mounts| !mounts.reaches(path)) {
                    return Some(false);
                }
                if checkout.is_none() && self.workflow_session.is_none() && changed.is_none() {
                    return None;
                }
                let captured = checkout.as_ref().is_some_and(|root| match drives {
                    Some(mounts) => mounts
                        .windows_path(root)
                        .is_some_and(|alias| is_contained_at(None, path, &alias)),
                    None => is_contained_at(self.place.as_ref(), path, root),
                });
                if !captured {
                    return Some(true);
                }
            }
            Source::Edit(_) => {}
        }
        changed.as_ref().map(|comparison| match comparison {
            Comparison::Changed(paths) if drives.is_some() => {
                paths.iter().any(|name| same_target(Path::new(name)))
            }
            Comparison::Changed(paths) => paths.contains(path.as_os_str()),
            Comparison::Running | Comparison::Written | Comparison::Uncovered => true,
            Comparison::Unrun => false,
        })
    }
}

/// Possible writers captured when the event reached the watcher, before its debounce or
/// a slower comparison for an earlier batch.
pub(crate) struct FileObservation {
    path: PathBuf,
    windows: bool,
    commands: Vec<Arc<Command>>,
}

impl FileObservation {
    fn matches(&self, command: &Command, drives: &HashMap<WslPlace, DriveMounts>) -> Option<bool> {
        if self.windows
            && let Some(guest) = distribution_place(command.place.as_ref())
        {
            return command.matches_drive(&self.path, drives.get(guest));
        }
        command.matches(&self.path, None)
    }

    /// Reports whether this notification adds candidates to the burst.
    pub(crate) fn merge(&mut self, other: Self) -> bool {
        if other.commands.is_empty() {
            return false;
        }
        let before = self.commands.len();
        let mut known = self
            .commands
            .iter()
            .map(Arc::as_ptr)
            .collect::<HashSet<_>>();
        self.commands.extend(
            other
                .commands
                .into_iter()
                .filter(|item| known.insert(Arc::as_ptr(item))),
        );
        self.commands.len() > before
    }
}

impl WorkflowEngine {
    /// Keeps the batch's candidates past expiry of the one-second cache.
    pub(crate) fn observe_path(&self, place: Option<&Place>, path: &Path) -> FileObservation {
        let path = path.to_owned();
        FileObservation {
            commands: self.file_writes.candidates(place, &path),
            windows: matches!(place, Some(Place::Windows(_))),
            path,
        }
    }

    /// Prefer the largest live chain. If none matched, omit only paths whose producer
    /// disappeared before comparison. Other changes in the burst can start their own chain.
    pub(crate) async fn file_chain(
        &self,
        spawner: &Spawner,
        paths: &[FileObservation],
    ) -> Result<(WorkflowRunChainPlace, HashSet<usize>), PortError> {
        let mut stale = HashSet::new();
        let mut by_writer = HashMap::<&str, Vec<(usize, &Command)>>::new();
        let mut sessions = HashMap::new();
        for (index, event) in paths.iter().enumerate() {
            for command in &event.commands {
                let id = command.writer.as_str();
                by_writer
                    .entry(id)
                    .or_insert_with(|| {
                        sessions.insert(id, command.workflow_session);
                        Vec::new()
                    })
                    .push((index, command));
            }
        }
        if by_writer.is_empty() {
            return Ok((WorkflowRunChainPlace::Starts {}, stale));
        }
        let writers = json_list_value(&sessions);
        let candidates = self
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&CANDIDATES)?;
                let candidates = statement
                    .query_map([writers], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            optional_text_column(row, 1, |text| WorkflowRunId::new(&text))?,
                            row.get::<_, Option<bool>>(2)?.unwrap_or(false),
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, PortError>(candidates)
            })
            .await?;
        let mut drives = HashMap::new();
        for (writer, root, is_from_error) in candidates {
            let Some(matching) = by_writer.remove(writer.as_str()) else {
                continue;
            };
            for (index, command) in &matching {
                if paths[*index].windows
                    && command.guest_edit().is_none()
                    && let Some(guest) = distribution_place(command.place.as_ref())
                    && !drives.contains_key(guest)
                {
                    let mounts = drive_mounts(spawner, guest).await.unwrap_or_else(|error| {
                        tracing::warn!(%error, "could not read the command's mounted drives");
                        None
                    });
                    drives.insert(
                        guest.clone(),
                        mounts.unwrap_or_else(DriveMounts::unavailable),
                    );
                }
            }
            let chain = root.map(|chain_root_run_id| WorkflowRunChainPlace::Joins {
                chain_root_run_id,
                is_from_error,
            });
            // A proven match wins before any unresolved comparison for this same writer.
            if let Some(chain) = &chain
                && matching
                    .iter()
                    .any(|(index, command)| paths[*index].matches(command, &drives) == Some(true))
            {
                return Ok((chain.clone(), stale));
            }
            for (index, command) in matching {
                let observation = &paths[index];
                if observation.matches(command, &drives).is_none() {
                    let mut changes = command.changed.clone();
                    while changes.borrow_and_update().is_none() {
                        changes.changed().await?;
                    }
                }
                if observation.matches(command, &drives) == Some(true) {
                    if let Some(chain) = chain {
                        return Ok((chain, stale));
                    }
                    stale.insert(index);
                }
            }
        }
        Ok((WorkflowRunChainPlace::Starts {}, stale))
    }
}
