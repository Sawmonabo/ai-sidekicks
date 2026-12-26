//! The copies across volumes under way, one entry from a copy's start to its end, whether it
//! succeeded or failed, and the followers of them. Each change replaces the whole list, and every
//! follower reads the copies of its project from the newest list. A copy is sent when it starts, on
//! a tick four times a second while it runs, and once more when it ends. Each tick counts the files
//! the copy has finished and what has reached the destination of the one it is copying, so one
//! large file moves the figure too. Each tick reads the file selected by the copy worker.

use std::error::Error;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::worktree::copy_progress::{WorktreeCopy, WorktreeCopyProgress};
use sidekicks_platforms::retain_file_attributes;
use sidekicks_std::file::tree_copy::TreeCopyFollower;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::task::AbortHandle;

/// How often a running copy's figure is sent: four times a second reads as steady progress on the
/// row and costs the stream next to nothing.
const COPY_PROGRESS_TICK: Duration = Duration::from_millis(250);

/// The copies across volumes a removal or a put-back makes, while they run, and their followers.
/// Cloning it shares the same list.
#[derive(Clone)]
pub struct WorktreeCopiesUnderWay {
    state: Arc<CopiesState>,
}

struct CopiesState {
    entries: Mutex<CopyEntries>,
    // The whole list as last sent; a follower reads only the newest, so nothing queues.
    published: watch::Sender<Vec<WorktreeCopy>>,
}

#[derive(Default)]
struct CopyEntries {
    next_id: u64,
    // In the order the copies began.
    entries: Vec<CopyEntry>,
}

struct CopyEntry {
    id: u64,
    // The caller's copy, holding its total; its copied bytes are set each time it is sent.
    copy: WorktreeCopy,
    // The bytes of the files the copy has finished.
    finished_bytes: u64,
    // The writer may have published a different file by the end of a tick.
    stage: Option<Arc<File>>,
    // Bytes written to the active stage, reset when the whole file is counted.
    bytes_in_flight: u64,
}

/// What a copy across volumes reports while it runs. Dropping it, whether the copy succeeded or
/// failed, takes the copy off the list, sends the list at once and stops its ticks.
pub(crate) struct WorktreeCopyReport {
    state: Arc<CopiesState>,
    entry_id: u64,
    ticking: Option<AbortHandle>,
}

/// One follower of the copies under way in a project, or in every project.
pub struct WorktreeCopyFollower {
    // `None` follows every project's copies.
    project_id: Option<ProjectId>,
    copies: watch::Receiver<Vec<WorktreeCopy>>,
    last_sent: Option<WorktreeCopyProgress>,
}

// No copy under way.
impl Default for WorktreeCopiesUnderWay {
    fn default() -> Self {
        Self {
            state: Arc::new(CopiesState {
                entries: Mutex::new(CopyEntries::default()),
                published: watch::channel(Vec::new()).0,
            }),
        }
    }
}

impl WorktreeCopiesUnderWay {
    /// List this copy at once and send the latest totals four times a second
    /// while its report is live. Call inside a Tokio runtime.
    pub(crate) fn begin(&self, copy: WorktreeCopy) -> WorktreeCopyReport {
        let mut report = self.register(copy);
        report.ticking = Some(
            tokio::spawn(tick_until_ended(Arc::clone(&self.state), report.entry_id)).abort_handle(),
        );
        report
    }

    fn register(&self, copy: WorktreeCopy) -> WorktreeCopyReport {
        let entry_id = {
            let mut entries = self.state.lock_entries();
            let entry_id = entries.next_id;
            entries.next_id += 1;
            entries.entries.push(CopyEntry {
                id: entry_id,
                copy,
                finished_bytes: 0,
                stage: None,
                bytes_in_flight: 0,
            });
            self.state.publish(&entries);
            entry_id
        };
        WorktreeCopyReport {
            state: Arc::clone(&self.state),
            entry_id,
            ticking: None,
        }
    }

    /// Relays the distribution's own byte counts without starting a second timer.
    pub(crate) fn report_progress(
        &self,
        report: &mut Option<WorktreeCopyReport>,
        copy: Option<WorktreeCopy>,
    ) {
        let Some(copy) = copy else {
            *report = None;
            return;
        };
        let progress = report.get_or_insert_with(|| self.register(copy.clone()));
        let mut entries = self.state.lock_entries();
        let entry = entries
            .find_mut(progress.entry_id)
            .expect("the copy stays listed until dropped");
        entry.finished_bytes = match &copy {
            WorktreeCopy::Removing { copied_bytes, .. }
            | WorktreeCopy::PuttingBack { copied_bytes, .. } => copied_bytes.get(),
        };
        entry.copy = copy;
        self.state.publish(&entries);
    }

    /// Follows the copies under way in `project_id`, or in every project when it is `None`: the
    /// follower's first read answers them at once, and each later read waits for them to change.
    pub fn follow(&self, project_id: Option<ProjectId>) -> WorktreeCopyFollower {
        WorktreeCopyFollower {
            project_id,
            copies: self.state.published.subscribe(),
            last_sent: None,
        }
    }
}

impl TreeCopyFollower for WorktreeCopyReport {
    fn file_began(&self, _destination: &Path, stage: &File) -> io::Result<()> {
        let stage = match retain_file_attributes(stage) {
            Ok(stage) => Arc::new(stage),
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "copy progress will count this file once it finishes"
                );
                return Ok(());
            }
        };
        let mut entries = self.state.lock_entries();
        let entry = entries
            .find_mut(self.entry_id)
            .expect("a copy stays listed until its report is dropped");
        entry.stage = Some(stage);
        Ok(())
    }

    fn file_copied(&self, bytes: u64) {
        let mut entries = self.state.lock_entries();
        let entry = entries
            .find_mut(self.entry_id)
            .expect("a copy stays listed until its report is dropped");
        entry.finished_bytes = entry.finished_bytes.saturating_add(bytes);
        entry.stage = None;
        entry.bytes_in_flight = 0;
    }
}

impl Drop for WorktreeCopyReport {
    fn drop(&mut self) {
        if let Some(ticking) = &self.ticking {
            ticking.abort();
        }
        let mut entries = self.state.lock_entries();
        entries.entries.retain(|entry| entry.id != self.entry_id);
        self.state.publish(&entries);
    }
}

impl WorktreeCopyFollower {
    /// The copies under way in the followed project: at once on the first call, then whenever they
    /// differ from the last answer. `None` once the list it follows is gone.
    pub async fn next(&mut self) -> Option<WorktreeCopyProgress> {
        loop {
            let progress = progress_in(self.project_id.as_ref(), &self.copies.borrow_and_update());
            // A change to another project's copy leaves this one's list as it was.
            if self.last_sent.as_ref() != Some(&progress) {
                self.last_sent = Some(progress.clone());
                return Some(progress);
            }
            self.copies.changed().await.ok()?;
        }
    }
}

impl CopiesState {
    fn lock_entries(&self) -> MutexGuard<'_, CopyEntries> {
        lock(&self.entries)
    }

    // Sent while the entries are held, so two changes reach the followers in the order made.
    fn publish(&self, entries: &CopyEntries) {
        self.published
            .send_replace(entries.entries.iter().map(CopyEntry::to_copy).collect());
    }
}

impl CopyEntries {
    fn find_mut(&mut self, entry_id: u64) -> Option<&mut CopyEntry> {
        self.entries.iter_mut().find(|entry| entry.id == entry_id)
    }
}

impl CopyEntry {
    fn to_copy(&self) -> WorktreeCopy {
        let mut copy = self.copy.clone();
        match &mut copy {
            WorktreeCopy::Removing {
                copied_bytes,
                total_bytes,
                ..
            }
            | WorktreeCopy::PuttingBack {
                copied_bytes,
                total_bytes,
                ..
            } => {
                // Never past the total, which also keeps the figure a safe integer.
                *copied_bytes = SafeInt::new(
                    self.finished_bytes
                        .saturating_add(self.bytes_in_flight)
                        .min(total_bytes.get()),
                )
                .expect("a figure no larger than a safe integer is one");
            }
        }
        copy
    }
}

fn project_id_of(copy: &WorktreeCopy) -> &ProjectId {
    match copy {
        WorktreeCopy::Removing { project_id, .. }
        | WorktreeCopy::PuttingBack { project_id, .. } => project_id,
    }
}

fn progress_in(project_id: Option<&ProjectId>, copies: &[WorktreeCopy]) -> WorktreeCopyProgress {
    WorktreeCopyProgress {
        copies: copies
            .iter()
            .filter(|copy| project_id.is_none_or(|project_id| project_id_of(copy) == project_id))
            .cloned()
            .collect(),
    }
}

// Read off the executor without holding the list lock. A completed or
// superseded stage contributes nothing to the next file.
async fn tick_until_ended(state: Arc<CopiesState>, entry_id: u64) {
    let mut warned = false;
    loop {
        tokio::time::sleep(COPY_PROGRESS_TICK).await;
        let stage = {
            let mut entries = state.lock_entries();
            let Some(entry) = entries.find_mut(entry_id) else {
                return;
            };
            entry.stage.clone()
        };
        if let Some(stage) = stage {
            let reading = Arc::clone(&stage);
            let bytes = tokio::task::spawn_blocking(move || reading.metadata())
                .await
                .map_err(std::io::Error::other)
                .and_then(|read| read);
            match bytes {
                Ok(metadata) => {
                    let mut entries = state.lock_entries();
                    if let Some(entry) = entries.find_mut(entry_id)
                        && entry
                            .stage
                            .as_ref()
                            .is_some_and(|file| Arc::ptr_eq(file, &stage))
                    {
                        entry.bytes_in_flight = metadata.len();
                    }
                }
                Err(error) if !warned => {
                    warned = true;
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "copy progress could not read the staged file's size"
                    );
                }
                Err(_) => {}
            }
        }
        let mut entries = state.lock_entries();
        if entries.find_mut(entry_id).is_none() {
            return;
        }
        state.publish(&entries);
    }
}
