//! Reports each write a chat makes in its managed workspace, as it lands: one watch over the
//! folder holding every chat's workspace serves them all, so no chat costs a watch of its own and
//! nothing scans on a timer.
//!
//! - The feed names a path and not what happened to it, and a removal reads like a write, so each
//!   change is read on disk, off the system's thread: a path that names nothing was removed.
//! - Repeated folder notices are coalesced by identity. A file can change without a new
//!   timestamp or size, so only the version store compares its content.
//! - A workspace's own `.git` folder and the workspace folder itself are the daemon's, not the
//!   chat's, so neither is reported.
//! - A watch started again once ready walks for what landed before it was armed, from the instant
//!   its owner hands it, so no write in between is lost.
//! - After each batch it has sent, the watch publishes the instant before which every write has
//!   been sent; a clean stop lets the batch under way finish, so that instant is where the next
//!   start walks from.
//! - Once its walk for the missed writes has sent them all, the watch sends the instant it walked
//!   to behind them on the same channel, so the reader keeps that instant only after it has
//!   recorded every write ahead of it, and a crash before then has the next start walk again.
//! - Every session a change names, a removal among them, is named to the owner's count of the
//!   files in that session's workspace, once per batch of changes.

use std::collections::HashSet;
use std::error::Error;
use std::ffi::OsStr;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use futures::future::BoxFuture;
use lru::LruCache;
use notify::{RecommendedWatcher, Watcher};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{EntryIdentity, entry_identity};
use sidekicks_std::file::bounded_read::run_on_own_thread;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_store::events::session::pending::PendingSessions;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::file_watch::{
    ChangeFeed, FileWatch, FileWatchError, FileWatchNotice, WalkFilter, WatchedRoot,
};
use crate::git::{GIT_ENTRY_NAME, is_checkout_path};

// An evicted folder costs another lookup in the version store on its next notice.
const RECENT_REPORTED_PATH_LIMIT: NonZeroUsize =
    NonZeroUsize::new(10_000).expect("the recent-path limit is not zero");

/// Keeps the instant the next start's walk for the chats' writes begins at, outside the folder
/// the walk reads.
pub trait ManagedWritesWatermark: Send + Sync {
    /// Stores `instant`, before which every write a chat made has been recorded; a failure is the
    /// keeper's to log, since the next start then walks from the instant stored before.
    fn store(&self, distribution: Option<WslPlace>, instant: SystemTime) -> BoxFuture<'_, ()>;
}

/// What the managed workspaces watch sends its reader, in the order it found them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagedWorkspaceReport {
    /// A distribution has resumed its walk from the last persisted watermark.
    Replaying(WslPlace),
    /// A write a chat made.
    Write(ManagedWorkspaceWrite),
    /// The watch's walk for the writes it had missed has sent every write changed before this
    /// instant ahead of it, so once those are recorded the next start may walk from here.
    CaughtUp(Option<WslPlace>, SystemTime),
}

/// One write a chat made in its managed workspace.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManagedWorkspaceWrite {
    /// The distribution that reported this write, set from the connection it arrived on.
    #[serde(skip)]
    pub distribution: Option<WslPlace>,
    /// The chat the written folder is made for, whose id names it; any chat holding the folder
    /// may have written it.
    pub session_id: SessionId,
    /// The written entry's path inside the session's workspace, as the system's bytes.
    pub relative_path: PathBuf,
    /// Whether a file was written or a folder made.
    pub kind: ManagedWorkspaceWriteKind,
}

/// What a chat wrote: a file, or a folder it made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ManagedWorkspaceWriteKind {
    /// A file's content or modified time moved.
    File,
    /// A folder was made.
    Folder,
}

/// Why the managed workspaces watch could not start or stopped; from then on no write is reported.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ManagedWorkspaceWatchError {
    /// The folder holding every chat's workspace could not be made.
    #[error("the managed workspaces folder could not be made")]
    FolderNotMade(#[source] io::Error),
    /// The watch could not start.
    #[error("the managed workspaces watch could not start")]
    NotStarted(#[source] FileWatchError),
    /// The watch failed, its folder removed among the causes.
    #[error("the managed workspaces watch failed")]
    Failed(#[source] FileWatchError),
    /// The read of the changed entries could not run on its thread or stopped before it answered.
    #[error("the managed workspaces watch's read stopped before it finished")]
    Interrupted(#[source] io::Error),
}

/// The one watch over every chat's managed workspace; [`ManagedWorkspaceWriteWatcher::stop`] ends
/// it once the batch under way is sent, and dropping it ends it at once.
pub(crate) struct ManagedWorkspaceWriteWatcher {
    task: JoinHandle<()>,
    stop: CancellationToken,
}

impl ManagedWorkspaceWriteWatcher {
    /// Makes `workspaces_folder` when absent, watches it, walks it once ready for every write
    /// changed at or after `missed_since`, and sends each write on `reports`, waiting for room so
    /// a slow reader slows only this watch; every session a change names, a removal among them, is
    /// added to `changed_folders`. After each batch it sent, it stores in `whole_since` the instant
    /// before which every write has been sent, and once that instant passes `missed_since` it
    /// sends it on `reports` too, once, behind the batch. When the watch cannot start or fails,
    /// the reason is logged and the receiver answers with the instant since which writes may be
    /// unreported, for the next watch's `missed_since`; it never answers otherwise.
    pub(crate) fn start(
        workspaces_folder: PathBuf,
        reports: mpsc::Sender<ManagedWorkspaceReport>,
        changed_folders: Arc<PendingSessions>,
        missed_since: SystemTime,
        whole_since: Arc<Mutex<SystemTime>>,
    ) -> (Self, oneshot::Receiver<SystemTime>) {
        let (failure_sender, failure) = oneshot::channel();
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let task = tokio::spawn(async move {
            let (outcome, unreported_since) =
                match open_watch::<RecommendedWatcher>(workspaces_folder).await {
                    Ok((mut watch, _feed)) => {
                        watch.catch_up(missed_since);
                        let outcome = report_writes(
                            &mut watch,
                            &reports,
                            &changed_folders,
                            &stopped,
                            &whole_since,
                            missed_since,
                        )
                        .await;
                        (outcome, *lock(&whole_since))
                    }
                    Err(error) => (Err(error), missed_since),
                };
            if let Err(error) = outcome {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "the managed workspaces watch stopped; chat writes are no longer reported"
                );
                if failure_sender.send(unreported_since).is_err() {
                    tracing::debug!("nobody waits for the managed workspaces watch's failure");
                }
            }
        });
        (Self { task, stop }, failure)
    }

    /// Whether the watch's task has ended, for any reason.
    pub(crate) fn has_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Ends the watch once the batch under way is sent, and waits for its task. Fails only when
    /// the task panicked.
    pub(crate) async fn stop(mut self) -> Result<(), JoinError> {
        self.stop.cancel();
        match (&mut self.task).await {
            Err(error) if error.is_panic() => Err(error),
            Ok(()) | Err(_) => Ok(()),
        }
    }
}

impl Drop for ManagedWorkspaceWriteWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// Makes the folder, since the system cannot watch a folder that does not exist yet, then watches
// it with every entry but a workspace's own `.git` folder covered.
async fn open_watch<W: Watcher + Send + 'static>(
    workspaces_folder: PathBuf,
) -> Result<(FileWatch<W>, ChangeFeed), ManagedWorkspaceWatchError> {
    tokio::fs::create_dir_all(&workspaces_folder)
        .await
        .map_err(ManagedWorkspaceWatchError::FolderNotMade)?;
    let filter = WalkFilter::new(|relative_path: &Path| {
        relative_path.components().nth(1) != Some(Component::Normal(OsStr::new(GIT_ENTRY_NAME)))
    });
    FileWatch::start(vec![WatchedRoot {
        path: workspaces_folder,
        filter,
    }])
    .await
    .map_err(ManagedWorkspaceWatchError::NotStarted)
}

// Reads the watch's notices until it fails, the reader of `reports` is gone or `stop` is
// canceled, storing in `whole_since` after each batch the instant before which every write has
// been sent, and sending behind the batch the first such instant past `missed_since`: the walk for
// the missed writes has sent them all by then. A walk that finds nothing sends no batch, so the
// instant is sent behind the next batch, or the clean stop stores `whole_since`.
async fn report_writes<W: Watcher + Send + 'static>(
    watch: &mut FileWatch<W>,
    reports: &mpsc::Sender<ManagedWorkspaceReport>,
    changed_folders: &PendingSessions,
    stop: &CancellationToken,
    whole_since: &Mutex<SystemTime>,
    missed_since: SystemTime,
) -> Result<(), ManagedWorkspaceWatchError> {
    let root = watch
        .roots()
        .first()
        .cloned()
        .expect("the watch is started on the workspaces folder alone");
    let mut reporter = WriteReporter {
        root,
        recent: LruCache::new(RECENT_REPORTED_PATH_LIMIT),
    };
    let mut is_caught_up = false;
    let mut incomplete = false;
    loop {
        let notice = tokio::select! {
            biased;
            () = stop.cancelled() => return Ok(()),
            notice = watch.next_notice() => notice,
        };
        let Some(notice) = notice else {
            return Ok(());
        };
        match notice {
            FileWatchNotice::Changed(paths) => {
                match reporter.report(paths, reports, changed_folders).await? {
                    Batch::Closed => return Ok(()),
                    Batch::Missed => incomplete = true,
                    Batch::Sent => {}
                }
                if incomplete {
                    continue;
                }
                let sent_before = watch.whole_since();
                *lock(whole_since) = sent_before;
                if !is_caught_up && sent_before > missed_since {
                    is_caught_up = true;
                    if reports
                        .send(ManagedWorkspaceReport::CaughtUp(None, sent_before))
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                }
            }
            FileWatchNotice::Incomplete => {
                incomplete = true;
                tracing::warn!(
                    "some managed workspace folders are unwatched and need another walk"
                );
            }
            FileWatchNotice::Failed(error) => {
                return Err(ManagedWorkspaceWatchError::Failed(error));
            }
        }
    }
}

// A changed path that names an entry inside one session's workspace.
struct Candidate {
    path: PathBuf,
    session_id: SessionId,
    relative_path: PathBuf,
}

// What one changed path holds now, read without following a link.
enum EntryReading {
    Missing,
    Neither,
    File,
    Folder(FolderSignature),
}

#[derive(Debug, PartialEq, Eq)]
struct FolderSignature {
    identity: EntryIdentity,
    created: Option<SystemTime>,
}

struct WriteReporter {
    root: PathBuf,
    recent: LruCache<PathBuf, FolderSignature>,
}

enum Batch {
    Sent,
    Missed,
    Closed,
}

impl WriteReporter {
    // Reads every changed path in one batch on a thread of its own and sends each new write, then
    // names each session the batch changed to `changed_folders`.
    async fn report(
        &mut self,
        paths: Vec<PathBuf>,
        reports: &mpsc::Sender<ManagedWorkspaceReport>,
        changed_folders: &PendingSessions,
    ) -> Result<Batch, ManagedWorkspaceWatchError> {
        let candidates: Vec<Candidate> = paths
            .into_iter()
            .filter_map(|path| self.candidate(path))
            .collect();
        if candidates.is_empty() {
            return Ok(Batch::Sent);
        }
        let changed_sessions: HashSet<SessionId> = candidates
            .iter()
            .map(|candidate| candidate.session_id)
            .collect();
        let candidates = Arc::new(candidates);
        let readings = read_entries(&candidates)
            .await
            .map_err(ManagedWorkspaceWatchError::Interrupted)?;
        let mut batch = Batch::Sent;
        for (candidate, reading) in candidates.iter().zip(readings) {
            let kind = match reading {
                Ok(EntryReading::Folder(signature)) => {
                    if self.recent.get(&candidate.path) == Some(&signature) {
                        continue;
                    }
                    self.recent.put(candidate.path.clone(), signature);
                    ManagedWorkspaceWriteKind::Folder
                }
                Ok(EntryReading::File) => {
                    self.recent.pop(&candidate.path);
                    ManagedWorkspaceWriteKind::File
                }
                Ok(EntryReading::Missing | EntryReading::Neither) => {
                    self.recent.pop(&candidate.path);
                    continue;
                }
                Err(error) => {
                    batch = Batch::Missed;
                    self.recent.pop(&candidate.path);
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a managed workspace's written entry could not be read, so its write is \
                         not reported"
                    );
                    continue;
                }
            };
            let write = ManagedWorkspaceWrite {
                distribution: None,
                session_id: candidate.session_id,
                relative_path: candidate.relative_path.clone(),
                kind,
            };
            if reports
                .send(ManagedWorkspaceReport::Write(write))
                .await
                .is_err()
            {
                return Ok(Batch::Closed);
            }
        }
        for session_id in changed_sessions {
            changed_folders.add(session_id);
        }
        Ok(batch)
    }

    // The session and the entry inside its workspace a changed path names; none for the workspace
    // folder itself, and none, logged, for a folder named for no session.
    fn candidate(&self, path: PathBuf) -> Option<Candidate> {
        let mut components = path.strip_prefix(&self.root).ok()?.components();
        let Some(Component::Normal(session_folder)) = components.next() else {
            return None;
        };
        let relative_path = components.as_path().to_path_buf();
        // A non-UTF-8 entry cannot name an artifact. Skip it before serializing the
        // report so the next write still reaches the host over this connection.
        if !is_checkout_path(&relative_path) || relative_path.to_str().is_none() {
            return None;
        }
        let Some(session_text) = session_folder.to_str() else {
            tracing::warn!(
                "the managed workspaces folder holds a folder named for no session; its change is \
                 not reported"
            );
            return None;
        };
        let session_id = match SessionId::new(session_text) {
            Ok(session_id) => session_id,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the managed workspaces folder holds a folder named for no session; its change \
                     is not reported"
                );
                return None;
            }
        };
        Some(Candidate {
            path,
            session_id,
            relative_path,
        })
    }
}

// Retry a missed batch independently of previous losses. On the final read keep every
// result so one lasting failure cannot prevent other writes reaching the store.
async fn read_entries(
    candidates: &Arc<Vec<Candidate>>,
) -> io::Result<Vec<io::Result<EntryReading>>> {
    let mut attempted = false;
    read_with_one_retry(
        || {
            let retry = std::mem::replace(&mut attempted, true);
            let candidates = Arc::clone(candidates);
            async move {
                run_on_own_thread("managed workspace write read", move || {
                    let mut readings = Vec::with_capacity(candidates.len());
                    for candidate in candidates.iter() {
                        let reading = read_entry(&candidate.path);
                        if !retry && let Err(error) = reading {
                            return Err(error);
                        }
                        readings.push(reading);
                    }
                    Ok(readings)
                })
                .await?
            }
        },
        |_| true,
    )
    .await
}

// The leaf determines the type of report. The version store rechecks the whole path
// without following links before accepting a folder or copying a file.
fn read_entry(path: &Path) -> io::Result<EntryReading> {
    let entry = match entry_identity(path) {
        Ok(entry) => entry,
        Err(error) if is_missing_entry(&error) => return Ok(EntryReading::Missing),
        Err(error) => return Err(error),
    };
    if entry.is_folder {
        // Some file systems keep no creation time; such a folder signs by its identity alone.
        let created = match entry.metadata.created() {
            Ok(created) => Some(created),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => None,
            Err(error) => return Err(error),
        };
        return Ok(EntryReading::Folder(FolderSignature {
            identity: entry.identity,
            created,
        }));
    }
    if !entry.metadata.is_file() {
        return Ok(EntryReading::Neither);
    }
    Ok(EntryReading::File)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime};

    use notify::event::{DataChange, ModifyKind};
    use notify::{Event, EventHandler, EventKind, NullWatcher};
    use sidekicks_store::events::session::pending::PendingSessions;
    use tokio::sync::mpsc;
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    use super::{
        ManagedWorkspaceReport, ManagedWorkspaceWrite, ManagedWorkspaceWriteKind, open_watch,
        report_writes,
    };
    use crate::file_watch::{FEED_CAPACITY, wait_for_the_next_whole_second};

    const SESSION: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e";
    const WAIT: Duration = Duration::from_secs(10);

    fn notice(paths: &[PathBuf]) -> Event {
        let event = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)));
        paths.iter().cloned().fold(event, Event::add_path)
    }

    // The next write reported, past any instant the walk caught up to; `None` once the watch ends.
    async fn received_write(
        reports: &mut mpsc::Receiver<ManagedWorkspaceReport>,
    ) -> Option<ManagedWorkspaceWrite> {
        loop {
            match reports.recv().await? {
                ManagedWorkspaceReport::Write(write) => return Some(write),
                ManagedWorkspaceReport::CaughtUp(..) | ManagedWorkspaceReport::Replaying(_) => {}
            }
        }
    }

    async fn next_write(
        reports: &mut mpsc::Receiver<ManagedWorkspaceReport>,
    ) -> ManagedWorkspaceWrite {
        timeout(WAIT, received_write(reports))
            .await
            .expect("a write is reported in time")
            .expect("the watch keeps reporting")
    }

    fn write(relative_path: &str, kind: ManagedWorkspaceWriteKind) -> ManagedWorkspaceWrite {
        ManagedWorkspaceWrite {
            distribution: None,
            session_id: sidekicks_contracts::session::id::SessionId::new(SESSION)
                .expect("a session id"),
            relative_path: PathBuf::from(relative_path),
            kind,
        }
    }

    fn session_folder(root: &Path) -> PathBuf {
        let session = root.join(SESSION);
        fs::create_dir_all(session.join(".git")).expect("the workspace and its .git are made");
        session
    }

    // Catches a lost feed left unread: a write whose notice was dropped from a full feed must
    // still be reported by the rescan the loss causes, a file written with its modified time set
    // an hour back among them, and an entry unchanged since the feed was last whole must not be.
    #[tokio::test]
    async fn managed_write_watch_rescans_after_the_feed_overflows() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let workspaces = scratch.path().join("workspaces");
        let session = session_folder(&workspaces);
        let unchanged = session.join("unchanged.txt");
        fs::write(&unchanged, "written before the watch").expect("written");
        age_by_an_hour(&unchanged);
        // The rescan counts whole seconds, so the unchanged file's last change is left a second
        // behind the watch's start.
        wait_for_the_next_whole_second().await;
        let (watch, mut feed) = open_watch::<NullWatcher>(workspaces)
            .await
            .expect("the watch starts");
        let session = watch.roots()[0].join(SESSION);
        fs::write(session.join("a.txt"), "written while the feed was full").expect("written");
        let unpacked = session.join("unpacked.txt");
        fs::write(&unpacked, "unpacked with its old time kept").expect("written");
        age_by_an_hour(&unpacked);

        // Nothing reads the feed yet, so it fills with notices the filter drops and the notices
        // for the writes are lost.
        let git_index = [session.join(".git").join("index")];
        for _ in 0..FEED_CAPACITY {
            feed.handle_event(Ok(notice(&git_index)));
        }
        feed.handle_event(Ok(notice(&[session.join("a.txt"), unpacked])));
        let (writes_sender, mut writes) = mpsc::channel(16);
        let task = tokio::spawn(async move {
            let mut watch = watch;
            let changed_folders = PendingSessions::default();
            let whole_since = Mutex::new(SystemTime::UNIX_EPOCH);
            let stop = CancellationToken::new();
            report_writes(
                &mut watch,
                &writes_sender,
                &changed_folders,
                &stop,
                &whole_since,
                SystemTime::UNIX_EPOCH,
            )
            .await
        });

        let mut reported = vec![next_write(&mut writes).await, next_write(&mut writes).await];
        reported.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        assert_eq!(
            reported,
            vec![
                write("a.txt", ManagedWorkspaceWriteKind::File),
                write("unpacked.txt", ManagedWorkspaceWriteKind::File),
            ]
        );
        assert!(
            timeout(Duration::from_millis(500), received_write(&mut writes))
                .await
                .is_err(),
            "the unchanged file is not reported"
        );
        task.abort();
    }

    fn age_by_an_hour(path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now() - Duration::from_secs(3_600)))
            .expect("the file is aged");
    }
}
