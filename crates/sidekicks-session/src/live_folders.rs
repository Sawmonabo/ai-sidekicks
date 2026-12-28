//! Live sessions keep their projects fetched and native project folders watched. In a
//! distribution, the open views hold their own watches, so restoring the list of sessions
//! never starts a guest. A mount change retires the old holds. Stream subscribers
//! follow the move independently. Review notes read the same working folder.
//!
//! - The follower runs on the log's commit hook, so it only marks the session due and starts its
//!   sync; a session is due at most once, and its syncs run one at a time.
//! - A failed hold leaves a previous hold on the same mount in place.
//!   Hold and subscription failures retry on the shared schedule.
//! - The shared managed write watch already follows chats on the host and in running
//!   distributions. Saved versions need no separate project watch.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use notify::{RecommendedWatcher, Watcher};
use rusqlite::Connection;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::waits::RETRY_WAITS;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_workspace::folder::canonical_path::listed_folder_key;
use sidekicks_workspace::git::diff::document::project_registration;
use sidekicks_workspace::git::diff::working::PlainCapture;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::repository::RequestSource;
use sidekicks_workspace::git::worktree::fetch::{BackgroundFetch, FetchHold};
use sidekicks_workspace::git::worktree::watch::{
    WatchHold, WatchSubscription, WatchTarget, WorkingFolderError, WorkingFolderWatcher,
};
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::review_note::diff_line::NotedLineReader;
use crate::review_note::store::{
    CheckedNoteReader, ReviewNoteFolderError, ReviewNoteFolders, SessionReviewNoteStore,
};

// The events after which a session may work somewhere else, or stop or start being live.
const SYNCING_EVENT_TYPES: [SessionEventType; 9] = [
    SessionEventType::SessionActivated,
    SessionEventType::SessionArchived,
    SessionEventType::SessionReactivated,
    SessionEventType::SessionClosed,
    SessionEventType::WorkspacePreparing,
    SessionEventType::WorkspacePrepared,
    SessionEventType::WorkspaceRootLost,
    SessionEventType::WorkspaceArchived,
    SessionEventType::SessionSweptToCheckout,
];

const SESSIONS_IN_STATE_SQL: &str = "SELECT id FROM sessions WHERE state = ? ORDER BY id";

/// What the live session folders read, hold and run.
pub struct LiveSessionFoldersDeps<W = RecommendedWatcher> {
    /// The pool sessions and their working folders are read on.
    pub reads: Arc<DatabaseReadPool>,
    /// The daemon's session storage root for the first snapshot of a plain project.
    pub data_folder: PathBuf,
    /// The daemon's git, for the review notes' line reads.
    pub git: GitRunner,
    /// The shared watches for live native projects and open views.
    pub watcher: Arc<WorkingFolderWatcher<W>>,
    /// The background fetch each live project's repository is held on.
    pub fetch: Arc<BackgroundFetch>,
}

/// Maintains native project watches and schedules fetches for live project sessions.
pub struct LiveSessionFolders<W = RecommendedWatcher> {
    deps: LiveSessionFoldersDeps<W>,
    held_by_session: Mutex<HashMap<SessionId, HeldFolder>>,
    // Each in-flight sync receives its own session's later commits, including during a wait.
    due: Mutex<HashMap<SessionId, watch::Sender<()>>>,
    syncs: TaskTracker,
    attachment: Mutex<Option<FollowerAttachment>>,
    stopping: CancellationToken,
    #[cfg(test)]
    synced: tokio::sync::watch::Sender<u64>,
}

// What a live session holds on its folder.
struct HeldFolder {
    repo_mount_id: RepoMountId,
    vcs_type: VcsType,
    // Only native projects need a watch without an open view.
    watch: Option<(PathBuf, WatchHold)>,
    _fetch: Option<FetchHold>,
}

// A live session's folder: where it is watched, and its repository.
struct LiveFolder {
    target: WatchTarget,
    is_project: bool,
}

/// Why the live sessions, or a session's folder, could not be read, synced or followed.
#[derive(Debug, thiserror::Error)]
pub enum LiveFolderError {
    /// The session's working folder could not be read.
    #[error(transparent)]
    Read(#[from] WorkingFolderReadError),
    /// The sessions' states could not be read.
    #[error("the sessions' states could not be read")]
    Database(#[from] rusqlite::Error),
    /// The read did not reach the database.
    #[error("a session's working folder could not be read")]
    Pool(#[from] DatabaseReadError),
    /// The folder's key could not be resolved (a permission refusal).
    #[error("a session's working folder could not be resolved")]
    Folder(#[source] io::Error),
    /// The folder could not be watched or followed.
    #[error(transparent)]
    Watch(#[from] WorkingFolderError),
}

impl<W: Watcher + Send + 'static> LiveSessionFolders<W> {
    /// Live session folders running with `deps`, holding nothing until [`start`](Self::start).
    pub fn new(deps: LiveSessionFoldersDeps<W>) -> Self {
        Self {
            deps,
            held_by_session: Mutex::new(HashMap::new()),
            due: Mutex::new(HashMap::new()),
            syncs: TaskTracker::new(),
            attachment: Mutex::new(None),
            stopping: CancellationToken::new(),
            #[cfg(test)]
            synced: tokio::sync::watch::Sender::new(0),
        }
    }

    /// Follows session commits and mount changes, starting with the live sessions.
    /// Fails when those sessions cannot be read.
    pub async fn start(
        self: &Arc<Self>,
        followers: &Arc<SessionEventFollowers>,
        attachments: watch::Receiver<()>,
    ) -> Result<(), LiveFolderError> {
        let follower_runtime = Handle::current();
        let folders = Arc::downgrade(self);
        // Runs on the writer's pump, so it only starts the sync.
        let attachment = followers.follow_all(move |event| {
            if SYNCING_EVENT_TYPES.contains(&event.envelope.event_type())
                && let Some(folders) = Weak::upgrade(&folders)
            {
                folders.start_sync(event.envelope.session_id(), &follower_runtime);
            }
            Ok(())
        });
        *lock(&self.attachment) = Some(attachment);
        self.sync_live().await?;
        let folders = Arc::clone(self);
        self.syncs
            .spawn(async move { folders.follow_mounts(attachments).await });
        Ok(())
    }

    /// Switches the sessions on a newly initialized mount to Git watches and background fetch.
    /// A lagged receiver names no mount, so every plain session is checked again.
    pub fn git_added(self: &Arc<Self>, mount_id: Option<RepoMountId>) {
        // An earlier read can still be installing its plain watch. Sample pending reads first,
        // so a read that completes between the two snapshots cannot fall through both.
        let mut sessions = self.deps.watcher.subscribed_sessions(mount_id);
        sessions.extend(self.lock_due().keys().copied());
        sessions.extend(self.lock_held().iter().filter_map(|(&session, held)| {
            (held.vcs_type == VcsType::None && mount_id.is_none_or(|id| held.repo_mount_id == id))
                .then_some(session)
        }));
        let runtime = Handle::current();
        for session in sessions {
            self.start_sync(session, &runtime);
        }
    }

    /// Stops following the log, waits for the syncs under way, then lets every hold go.
    pub async fn stop(&self) {
        self.stopping.cancel();
        let attachment = lock(&self.attachment).take();
        drop(attachment);
        self.syncs.close();
        self.syncs.wait().await;
        let held = std::mem::take(&mut *self.lock_held());
        drop(held);
    }

    // Detach and replacement commit before a session gets its next workspace event. Include
    // in-flight reads and old holds even when the affected session just left the live list.
    async fn sync_live(self: &Arc<Self>) -> Result<(), LiveFolderError> {
        let mut sessions = self.deps.watcher.subscribed_sessions(None);
        sessions.extend(self.lock_due().keys().copied());
        sessions.extend(self.lock_held().keys().copied());
        let live = self
            .deps
            .reads
            .read(ReadLength::Long, read_live_sessions)
            .await;
        if let Ok(current) = &live {
            sessions.extend(current.iter().copied());
        }
        let runtime = Handle::current();
        for session_id in sessions {
            self.start_sync(session_id, &runtime);
        }
        live.map(drop)
    }

    async fn follow_mounts(self: &Arc<Self>, mut changes: watch::Receiver<()>) {
        loop {
            tokio::select! {
                biased;
                () = self.stopping.cancelled() => return,
                result = changes.changed() => {
                    if result.is_err() {
                        return;
                    }
                }
            }
            let mut waits = RETRY_WAITS.into_iter();
            while let Err(error) = self.sync_live().await {
                let wait = waits.next();
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    retrying = wait.is_some(),
                    "reading the live sessions after a project change failed"
                );
                let Some(delay) = wait else { break };
                tokio::select! {
                    () = self.stopping.cancelled() => return,
                    result = changes.changed() => {
                        if result.is_err() {
                            return;
                        }
                        waits = RETRY_WAITS.into_iter();
                    }
                    () = tokio::time::sleep(delay) => {}
                }
            }
        }
    }

    // A newer commit wakes this session immediately, even during a retry wait.
    fn start_sync(self: &Arc<Self>, session_id: SessionId, runtime: &Handle) {
        let mut due = self.lock_due();
        if self.stopping.is_cancelled() {
            return;
        }
        if let Some(current) = due.get(&session_id) {
            current.send_replace(());
            return;
        }
        let (send, changes) = watch::channel(());
        due.insert(session_id, send);
        let folders = Arc::clone(self);
        self.syncs.spawn_on(
            async move { folders.sync(session_id, changes).await },
            runtime,
        );
    }

    // A session has a single reader. Retire it under the same lock that records a new commit.
    async fn sync(&self, session_id: SessionId, mut changes: watch::Receiver<()>) {
        let mut waits = RETRY_WAITS.into_iter();
        loop {
            changes.borrow_and_update();
            if !self.stopping.is_cancelled()
                && let Err(error) = self.sync_now(&session_id, &changes).await
            {
                let wait = waits.next();
                tracing::warn!(
                    session_id = %session_id,
                    error = &error as &(dyn Error + 'static),
                    retrying = wait.is_some(),
                    "following the working folder of a session failed"
                );
                if let Some(delay) = wait {
                    tokio::select! {
                        biased;
                        () = self.stopping.cancelled() => {}
                        _ = changes.changed() => {
                            waits = RETRY_WAITS.into_iter();
                            continue;
                        }
                        () = tokio::time::sleep(delay) => continue,
                    }
                }
            }
            let mut due = self.lock_due();
            if !self.stopping.is_cancelled() && changes.has_changed().unwrap_or(false) {
                waits = RETRY_WAITS.into_iter();
                continue;
            }
            due.remove(&session_id);
            break;
        }
        #[cfg(test)]
        self.synced.send_modify(|count| *count += 1);
    }

    async fn sync_now(
        &self,
        session_id: &SessionId,
        changes: &watch::Receiver<()>,
    ) -> Result<(), LiveFolderError> {
        let session = *session_id;
        let live = self
            .deps
            .reads
            .read(ReadLength::Short, move |connection| {
                read_live_folder(connection, &session)
            })
            .await;
        // Even if the new hold fails, readers must know their old checkout no longer applies.
        let held = match live {
            Ok(live) => self.update_hold(session_id, live, changes).await,
            Err(error) => Err(error),
        };
        let followed = self.deps.watcher.follow(session_id).await;
        held?;
        followed?;
        Ok(())
    }

    async fn update_hold(
        &self,
        session_id: &SessionId,
        live: Option<LiveFolder>,
        changes: &watch::Receiver<()>,
    ) -> Result<(), LiveFolderError> {
        let Some(live) = live.filter(|live| live.is_project) else {
            let released = self.lock_held().remove(session_id);
            drop(released);
            return Ok(());
        };
        // An old mount cannot keep a watch or a fetch while a replacement is unavailable.
        let retired = {
            let mut held = self.lock_held();
            match held.get(session_id) {
                Some(old) if old.repo_mount_id != live.target.repo_mount_id => {
                    held.remove(session_id)
                }
                _ => None,
            }
        };
        drop(retired);
        let target = &live.target;
        let key = match &target.place {
            Some(Place::Wsl(_)) => None,
            _ => Some(
                listed_folder_key(&self.deps.git, target.place.as_ref(), &target.folder)
                    .await
                    .map_err(LiveFolderError::Folder)?,
            ),
        };
        if self.lock_held().get(session_id).is_some_and(|held| {
            held.vcs_type == target.vcs_type
                && match (&held.watch, &key) {
                    (None, None) => true,
                    (Some((folder, watch)), Some(key)) => {
                        folder == key && watch.belongs_to(target.repo_mount_id)
                    }
                    _ => false,
                }
        }) {
            return Ok(());
        }
        // Keep any shared work running while moving within the same mount.
        let watch = match key {
            Some(key) => Some((key, self.deps.watcher.hold(target).await?)),
            None => None,
        };
        // A commit during the lookup or watch startup supersedes this read. Check under the
        // commit listener's lock before the first fetch can join the queue.
        let due = self.lock_due();
        if self.stopping.is_cancelled() || changes.has_changed().unwrap_or(true) {
            return Ok(());
        }
        let fetch = (target.vcs_type == VcsType::Git)
            .then(|| self.deps.fetch.keep_fresh(target.repo_mount_id));
        let previous = self.lock_held().insert(
            *session_id,
            HeldFolder {
                repo_mount_id: target.repo_mount_id,
                vcs_type: target.vcs_type,
                watch,
                _fetch: fetch,
            },
        );
        drop(due);
        drop(previous);
        Ok(())
    }

    // The same registered project must own the whole batch, including a guest checkout.
    async fn note_project(
        &self,
        session_id: SessionId,
        url: Option<&HostingAddress>,
    ) -> Result<Option<(SessionWorkingFolder, Sha256Hex, Option<RequestSource>)>, LiveFolderError>
    {
        let working = self
            .deps
            .reads
            .read(ReadLength::Short, move |connection| {
                read_working_folder(connection, &session_id).map_err(LiveFolderError::Read)
            })
            .await?;
        let registration = project_registration(&self.deps.git, &self.deps.reads, &working)
            .await
            .map_err(LiveFolderError::Folder)?;
        let Some(registration) = registration else {
            return Ok(None);
        };
        let linked = match (url, &working.repository) {
            (Some(url), Some(repo)) if repo.vcs_type == VcsType::Git => RequestSource::resolve(
                &self.deps.git,
                &self.deps.reads,
                working.place.as_ref(),
                repo.checkout(),
                url,
            )
            .await
            .map_err(LiveFolderError::Folder)?,
            (Some(_), _) => return Ok(None),
            (None, _) => None,
        };
        Ok(Some((working, registration, linked)))
    }

    fn lock_held(&self) -> MutexGuard<'_, HashMap<SessionId, HeldFolder>> {
        // The map holds no invariant a panicking holder could break.
        lock(&self.held_by_session)
    }

    fn lock_due(&self) -> MutexGuard<'_, HashMap<SessionId, watch::Sender<()>>> {
        // The set holds no invariant a panicking holder could break.
        lock(&self.due)
    }
}

impl<W: Watcher + Send + 'static> LiveSessionFolders<W> {
    /// The review note store writing through `writer` and reading and following each session's
    /// working folder through these folders.
    pub fn review_note_store(
        self: &Arc<Self>,
        writer: Arc<DatabaseWriter>,
    ) -> SessionReviewNoteStore {
        SessionReviewNoteStore::new(
            Arc::clone(&self.deps.reads),
            writer,
            Arc::clone(self) as Arc<dyn ReviewNoteFolders>,
        )
    }
}

impl<W: Watcher + Send + 'static> ReviewNoteFolders for LiveSessionFolders<W> {
    fn open_line_reader(
        &self,
        session_id: SessionId,
        url: Option<HostingAddress>,
    ) -> BoxFuture<'_, Option<CheckedNoteReader<'_>>> {
        async move {
            let project = match self.note_project(session_id, url.as_ref()).await {
                Ok(project) => project?,
                Err(error) => {
                    tracing::warn!(%error, "the review checkout is unavailable");
                    return None;
                }
            };
            let working = &project.0;
            let repository = working.repository.as_ref()?;
            let mut reader = NotedLineReader::new(
                self.deps.git.clone(),
                working.place.clone(),
                project.2.as_ref().map_or_else(
                    || repository.checkout().to_owned(),
                    |source| source.root.clone(),
                ),
            );
            if repository.vcs_type == VcsType::None {
                reader.use_plain_capture(
                    self.deps.data_folder.clone(),
                    PlainCapture {
                        session_id,
                        lineage_id: repository.lineage_id,
                    },
                );
            }
            let recheck = async move {
                match self.note_project(session_id, url.as_ref()).await {
                    Ok(now) => now.as_ref() == Some(&project),
                    Err(error) => {
                        tracing::warn!(%error, "the review checkout could not be verified");
                        false
                    }
                }
            }
            .boxed();
            Some(CheckedNoteReader { reader, recheck })
        }
        .boxed()
    }

    fn follow_working_folder(
        &self,
        session_id: SessionId,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> BoxFuture<'_, Result<Option<WatchSubscription>, ReviewNoteFolderError>> {
        async move {
            match self
                .deps
                .watcher
                .subscribe(&session_id, Arc::new(move |_change| on_change()))
                .await
            {
                Ok(watch) => Ok(Some(watch)),
                Err(error @ (WorkingFolderError::Folder(_) | WorkingFolderError::Start(_))) => {
                    tracing::warn!(%error, "the review folder watch is unavailable");
                    Ok(None)
                }
                Err(error) => Err(ReviewNoteFolderError(Box::new(error))),
            }
        }
        .boxed()
    }
}

// The folder `session_id` works in while it is live, `None` when it is not live or works in no
// folder on an attached mount.
fn read_live_folder(
    connection: &Connection,
    session_id: &SessionId,
) -> Result<Option<LiveFolder>, LiveFolderError> {
    let state = read_session_state(connection, session_id)?;
    if state != Some(SessionState::Active) {
        return Ok(None);
    }
    Ok(live_folder_of(read_working_folder(connection, session_id)?))
}

// Where a session's working folder is watched, `None` while it has no root on an attached mount.
fn live_folder_of(working: SessionWorkingFolder) -> Option<LiveFolder> {
    let (folder, repository) = working.working_folder.zip(working.repository)?;
    Some(LiveFolder {
        target: WatchTarget {
            folder: repository.watch_folder(folder),
            repo_mount_id: repository.repo_mount_id,
            vcs_type: repository.vcs_type,
            place: working.place,
        },
        is_project: repository.is_project(),
    })
}

// The sessions live now.
fn read_live_sessions(connection: &Connection) -> Result<Vec<SessionId>, LiveFolderError> {
    Ok(connection
        .prepare_cached(SESSIONS_IN_STATE_SQL)?
        .query_map([<&'static str>::from(SessionState::Active)], |row| {
            text_column(row, 0, |text| SessionId::new(&text))
        })?
        .collect::<rusqlite::Result<_>>()?)
}
