//! A chat's managed workspace: the git-initialized folder `<home>/.ai-sidekicks/workspaces/<session
//! or arrival mount id>` the daemon registers as the chat's managed mount, held by
//! that chat and every chat a plan hands off to in it, kept while they are archived, and deleted
//! whole when its last holder is purged or when its create stopped before the chat was born. It
//! holds the one watch over every chat's workspace, which walks at its start for every write since
//! the instant its owner hands it, and starts it again whenever a create finds the folder holding
//! them gone, since the watch ends with it, or the watch ended; the watch started again walks for
//! every write made since the earlier one last told them all, or for every entry in a folder made
//! again. A clean stop lets the watch send the batch under way, and
//! [`ManagedWorkspaceService::whole_since`] then names the instant the next start walks from. Each
//! change the watch names recounts the files in that chat's folder onto its managed mount's row,
//! which the sessions list reads as the document count of every chat holding it.

use std::error::Error;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{Spawner, wsl};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::bounded_read::run_on_own_thread;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::pending::PendingSessions;
use tokio::sync::mpsc;
use tokio::sync::oneshot::{self, error::TryRecvError};
use tokio::task::JoinError;
use tokio_util::task::AbortOnDropHandle;

use super::{Task, watch_distributions};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::{GitCall, GitError, GitRunner, in_folder};
use crate::git::transfer::{self, Installation, TransferError, WorkspacePayload};
use crate::git::worktree::watch::WorkingFolderWatcher;
use crate::managed::write_watcher::{ManagedWorkspaceReport, ManagedWorkspaceWriteWatcher};
use crate::repo::mount::service::{RepoMountService, RepoMountServiceError};
use crate::wsl::distribution_place;

/// The folder in service storage that holds the chats' own repositories.
pub const MANAGED_WORKSPACES_FOLDER_NAME: &str = "workspaces";

// `git init` writes a handful of files; a slow disk still finishes well inside this.
const GIT_INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The sessions list, told of a chat whose document count moved, which no event carries.
pub trait SessionListRefresh: Send + Sync {
    /// Names a session whose listed facts changed, once the write that changed them committed.
    fn refresh_session(&self, session_id: SessionId);
}

/// Consumers of the shared managed-folder watch on this machine and its distributions.
#[derive(Clone)]
pub struct ManagedWorkspaceSignals {
    /// Refresh every chat whose displayed document count changed.
    pub list_feed: Arc<dyn SessionListRefresh>,
    /// Notify open file readers without keeping the working-folder service alive.
    pub folder_watch: Weak<WorkingFolderWatcher>,
}

/// A chat's managed workspace as its create made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedWorkspace {
    /// Its managed mount.
    pub repo_mount_id: RepoMountId,
    /// The workspace folder, with every link resolved: the mount's canonical root.
    pub path: PathBuf,
    /// Where the folder is; `None` on macOS and Linux.
    pub place: Option<Place>,
}

/// Why making or deleting a chat's managed workspace failed.
#[derive(Debug, thiserror::Error)]
pub enum ManagedWorkspaceError {
    /// The folder holding every chat's workspace could not be made or resolved.
    #[error("the managed workspaces folder could not be made")]
    WorkspacesFolder(#[source] io::Error),
    /// The mount row could not be written or deleted, or was refused.
    #[error(transparent)]
    Mount(#[from] RepoMountServiceError),
    /// The chat's workspace folder could not be made.
    #[error("the chat's workspace folder could not be made")]
    Folder(#[source] io::Error),
    /// git could not make the folder a repository.
    #[error("the chat's workspace could not be made a git repository")]
    Init(#[source] GitError),
    /// The chat's workspace folder could not be removed.
    #[error("the chat's workspace folder could not be removed")]
    Removal(#[source] io::Error),
    /// Making the workspace failed after its row was written, and removing what it had made
    /// failed too; both causes are kept.
    #[error(transparent)]
    MadeAndNotRemoved(Box<CleanupFailures<ManagedWorkspaceError>>),
}

/// Makes and deletes chats' managed workspaces, each with its managed mount row, and reports the
/// writes chats make in them.
pub struct ManagedWorkspaceService {
    workspaces_folder: PathBuf,
    place: Option<Place>,
    repo_mounts: Arc<RepoMountService>,
    git: GitRunner,
    changed_folders: Arc<PendingSessions>,
    // `None` once stopped, so no watch starts again.
    write_watch: Mutex<Option<WriteWatch>>,
    // The instant before which every write a chat made has been sent, across every watch started.
    whole_since: Arc<Mutex<SystemTime>>,
    background: Mutex<Option<AbortOnDropHandle<()>>>,
}

// The watch over every chat's workspace, the channel it answers on when it ends, and the sender
// a watch started again reports on.
struct WriteWatch {
    watcher: ManagedWorkspaceWriteWatcher,
    failure: oneshot::Receiver<SystemTime>,
    reports: mpsc::Sender<ManagedWorkspaceReport>,
}

/// The managed repositories under `home_folder`. A folder uses its founding
/// chat id or, for an arriving chat, the receiver's reserved mount id.
pub fn managed_workspaces_folder(home_folder: &Path) -> PathBuf {
    home_folder
        .join(DAEMON_DATA_FOLDER_NAME)
        .join(MANAGED_WORKSPACES_FOLDER_NAME)
}

impl ManagedWorkspaceService {
    /// The workspaces under `home_folder`, which is in `place` (`None` on macOS and Linux), their
    /// rows written through `repo_mounts`, each made a repository through `git`, and every write a
    /// chat makes in one sent on `reports`; starts the watch that reports them, walking first for
    /// every write since `missed_since` (the instant [`Self::whole_since`] named at the last clean
    /// stop, or the one the reader of `reports` kept once it had recorded every write a walk sent
    /// ahead of it), and the task that recounts a chat folder's files on each change and names
    /// every chat holding the folder to `signals` when its count moved. Dropping the service
    /// ends both.
    pub fn new(
        home_folder: &Path,
        place: Option<Place>,
        repo_mounts: Arc<RepoMountService>,
        git: GitRunner,
        reports: mpsc::Sender<ManagedWorkspaceReport>,
        signals: ManagedWorkspaceSignals,
        missed_since: SystemTime,
    ) -> Self {
        let workspaces_folder = managed_workspaces_folder(home_folder);
        let changed_folders = Arc::new(PendingSessions::default());
        let whole_since = Arc::new(Mutex::new(missed_since));
        let write_watch = WriteWatch::start(
            workspaces_folder.clone(),
            reports.clone(),
            Arc::clone(&changed_folders),
            missed_since,
            &whole_since,
        );
        let counts = DocumentCounts {
            repo_mounts: Arc::clone(&repo_mounts),
            signals,
        };
        let background = {
            let workspaces_folder = workspaces_folder.clone();
            let changed_folders = Arc::clone(&changed_folders);
            let spawner = git.spawner().clone();
            let place = place.clone();
            let watermark = super::watermark::managed_writes_watermark_path(home_folder);
            AbortOnDropHandle::new(tokio::spawn(async move {
                tokio::join!(
                    count_documents(workspaces_folder, changed_folders, |session_id, count| {
                        counts.store(session_id, place.as_ref(), count)
                    }),
                    watch_distributions(spawner, reports, counts.clone(), watermark),
                );
            }))
        };
        Self {
            workspaces_folder,
            place,
            repo_mounts,
            git,
            changed_folders,
            write_watch: Mutex::new(Some(write_watch)),
            whole_since,
            background: Mutex::new(Some(background)),
        }
    }

    /// Ends the watch of the chats' writes once the batch under way is sent, which drops the last
    /// sender of `reports`, so their reader ends after the writes already sent, and ends the
    /// recount of the chats' files, waiting for both. A write the watch had not yet sent is walked
    /// for at the next start from [`Self::whole_since`]. A create after it starts no watch. Fails
    /// only when the watch's or the recount's task panicked.
    pub async fn stop(&self) -> Result<(), JoinError> {
        let write_watch = lock(&self.write_watch).take();
        // The recount ends whatever the watch's end answered.
        let watched = match write_watch {
            Some(write_watch) => write_watch.watcher.stop().await,
            None => Ok(()),
        };
        let counting = lock(&self.background).take();
        if let Some(counting) = counting {
            counting.abort();
            match counting.await {
                Err(error) if error.is_panic() => return Err(error),
                Ok(()) | Err(_) => {}
            }
        }
        watched
    }

    /// The instant before which every write a chat made in its workspace has been sent on the
    /// service's `reports`: once their reader has recorded them all after [`Self::stop`], the
    /// instant the next start walks from.
    pub fn whole_since(&self) -> SystemTime {
        *lock(&self.whole_since)
    }

    /// The launcher that owns the connections used to choose and reach a chat's distribution.
    pub fn spawner(&self) -> &Spawner {
        self.git.spawner()
    }

    /// Makes the chat's workspace folder, makes it a git repository and registers it as the chat's
    /// managed mount. Refuses `repoMount.alreadyAttached` when the session already has one, before
    /// touching any folder; a failure after the row is written removes the folder and the row, and
    /// fails with [`ManagedWorkspaceError::MadeAndNotRemoved`] when that removal fails too.
    pub async fn create(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
    ) -> Result<ManagedWorkspace, ManagedWorkspaceError> {
        let place = place.or(self.place.as_ref());
        let workspace_path = self.workspace_path(session_id, place).await?;
        // The row first: its unique index refuses a second create before the first's folder is
        // touched.
        let repo_mount_id = self
            .repo_mounts
            .attach_managed(session_id, &workspace_path, place, None)
            .await?;
        let made = if let Some(distribution) = distribution_place(place) {
            wsl::request::<()>(
                self.spawner(),
                distribution,
                &Task::Create(session_id).request(),
            )
            .await
            .map_err(ManagedWorkspaceError::Folder)
        } else {
            make_repository(&self.git, place, &workspace_path).await
        };
        if let Err(creation_failure) = made {
            return Err(
                match self.remove(session_id, place, Some(repo_mount_id)).await {
                    Ok(()) => creation_failure,
                    Err(removal_failure) => {
                        ManagedWorkspaceError::MadeAndNotRemoved(Box::new(CleanupFailures::new(
                            creation_failure,
                            vec![removal_failure],
                            "making a chat's managed workspace",
                        )))
                    }
                },
            );
        }
        Ok(ManagedWorkspace {
            repo_mount_id,
            path: workspace_path,
            place: place.cloned(),
        })
    }

    async fn workspace_path(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
    ) -> Result<PathBuf, ManagedWorkspaceError> {
        let workspace_path = if let Some(distribution) = distribution_place(place) {
            wsl::request::<PathBuf>(
                self.spawner(),
                distribution,
                &Task::Prepare(session_id).request(),
            )
            .await
            .map_err(ManagedWorkspaceError::WorkspacesFolder)?
        } else {
            let had_folder = tokio::fs::try_exists(&self.workspaces_folder)
                .await
                .map_err(ManagedWorkspaceError::WorkspacesFolder)?;
            let path = prepare(&self.workspaces_folder, session_id)
                .await
                .map_err(ManagedWorkspaceError::WorkspacesFolder)?;
            self.keep_write_watch(had_folder);
            path
        };
        Ok(workspace_path)
    }

    /// Prepare or undo only the receiver's privately recorded mount. A reserved
    /// folder has no live session or purge rights until the binding transaction.
    pub async fn transfer(
        &self,
        session: SessionId,
        mount: RepoMountId,
        place: Option<&Place>,
        payload: &WorkspacePayload,
        abort: bool,
    ) -> Result<ManagedWorkspace, TransferError> {
        if place.is_none() && self.place.is_some() {
            return Err(TransferError::Changed);
        }
        // Folder names use the same UUID representation as the managed watch.
        let name = SessionId::new(mount.text().as_str()).map_err(|error| {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the receiving mount id cannot name a chat folder"
            );
            TransferError::Invalid
        })?;
        let path = self
            .workspace_path(name, place)
            .await
            .map_err(io::Error::other)?;
        let workspace = ManagedWorkspace {
            repo_mount_id: mount,
            path,
            place: place.cloned(),
        };
        if !self
            .repo_mounts
            .reserved_chat(session, mount, &workspace.path, place)
            .await
            .map_err(|error| match error {
                RepoMountServiceError::Refused(_) => TransferError::Conflict,
                other @ (RepoMountServiceError::Read(_)
                | RepoMountServiceError::Row(_)
                | RepoMountServiceError::Write(_)
                | RepoMountServiceError::HealthProjection(_)
                | RepoMountServiceError::Folder(_)
                | RepoMountServiceError::DetachNotificationIncomplete { .. }
                | RepoMountServiceError::DetachArchivalsUnread { .. }) => {
                    TransferError::File(io::Error::other(other))
                }
            })?
        {
            if abort {
                return Ok(workspace);
            }
            self.repo_mounts
                .attach_managed(session, &workspace.path, place, Some(mount))
                .await
                .map_err(io::Error::other)?;
        }
        transfer::install(
            &self.git,
            place,
            payload,
            &workspace.path,
            Installation::Chat,
            abort,
        )
        .await?;
        if abort {
            self.repo_mounts
                .release_reserved_chat(session, mount)
                .await
                .map_err(io::Error::other)?;
        } else {
            // A guest or native watch can have observed only part of the copy.
            let count = transfer::chat_document_count(payload).await?;
            self.repo_mounts
                .record_document_count(name, place, count)
                .await
                .map_err(io::Error::other)?;
        }
        Ok(workspace)
    }

    /// Deletes the workspace folder made for the chat whole, then its mount row and every row on
    /// it. A session with no managed workspace changes nothing, so a repeat is safe. Fails with the
    /// read's, the removal's or the write's failure.
    pub async fn delete(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
    ) -> Result<(), ManagedWorkspaceError> {
        let repo_mount_id = self.repo_mounts.read_managed_mount_id(session_id).await?;
        self.remove(session_id, place, repo_mount_id).await
    }

    /// Remove a released repository by its stable folder key. The caller removes
    /// its rows in the last holder's purge. Missing folders are already gone.
    /// A transfer reservation has its own verified rollback and never enters this purge.
    pub async fn delete_folder(
        &self,
        folder_key: SessionId,
        place: Option<&Place>,
    ) -> Result<(), ManagedWorkspaceError> {
        if let Some(distribution) = distribution_place(place) {
            wsl::request(
                self.spawner(),
                distribution,
                &Task::Delete(folder_key).request(),
            )
            .await
        } else {
            sidekicks_std::file::remove_tree_awaited(
                &self.workspaces_folder.join(folder_key.to_string()),
            )
            .await
        }
        .map_err(ManagedWorkspaceError::Removal)
    }

    // Starts the watch again when the folder it watched was gone or it has ended, since a watch
    // whose folder is removed ends and a folder made again is not watched by it. The new watch
    // walks for every entry of a folder made again, all of it new, and otherwise for every write
    // since the ended watch last told them all.
    fn keep_write_watch(&self, had_folder: bool) {
        let mut write_watch = lock(&self.write_watch);
        let Some(write_watch) = write_watch.as_mut() else {
            return;
        };
        let missed_since = if had_folder {
            match write_watch.writes_missed_since() {
                Some(missed_since) => missed_since,
                None => return,
            }
        } else {
            UNIX_EPOCH
        };
        *write_watch = WriteWatch::start(
            self.workspaces_folder.clone(),
            write_watch.reports.clone(),
            Arc::clone(&self.changed_folders),
            missed_since,
            &self.whole_since,
        );
    }

    // The folder before the rows: a removal that fails leaves the row naming what is still on disk.
    async fn remove(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
        repo_mount_id: Option<RepoMountId>,
    ) -> Result<(), ManagedWorkspaceError> {
        self.delete_folder(session_id, place).await?;
        if let Some(repo_mount_id) = repo_mount_id {
            self.repo_mounts.delete_managed(repo_mount_id).await?;
        }
        Ok(())
    }
}

/// Resolves the enclosing folder before the mount row is inserted, without touching its child.
pub(super) async fn prepare(folder: &Path, session_id: SessionId) -> io::Result<PathBuf> {
    tokio::fs::create_dir_all(folder).await?;
    Ok(resolve_real_path(folder)
        .await?
        .join(session_id.to_string()))
}

/// Makes an empty repository, ignoring the person's Git template and any hooks in it.
pub(super) async fn make_repository(
    git: &GitRunner,
    place: Option<&Place>,
    workspace_path: &Path,
) -> Result<(), ManagedWorkspaceError> {
    tokio::fs::create_dir_all(workspace_path)
        .await
        .map_err(ManagedWorkspaceError::Folder)?;
    init_repository(git, place, workspace_path)
        .await
        .map_err(ManagedWorkspaceError::Init)
}

/// Initialize an already selected empty directory without hooks or templates.
pub(crate) async fn init_repository(
    git: &GitRunner,
    place: Option<&Place>,
    workspace_path: &Path,
) -> Result<(), GitError> {
    let call = GitCall::write(in_folder(
        workspace_path,
        &["init", "--quiet", "--template="],
    ))
    .with_timeout(Some(GIT_INIT_TIMEOUT));
    git.run(place, call).await.map(drop)
}

impl WriteWatch {
    // Starts the watch, which walks for every write changed at or after `missed_since` once
    // ready, keeping `whole_since` from that instant on.
    fn start(
        workspaces_folder: PathBuf,
        reports: mpsc::Sender<ManagedWorkspaceReport>,
        changed_folders: Arc<PendingSessions>,
        missed_since: SystemTime,
        whole_since: &Arc<Mutex<SystemTime>>,
    ) -> Self {
        *lock(whole_since) = missed_since;
        let (watcher, failure) = ManagedWorkspaceWriteWatcher::start(
            workspaces_folder,
            reports.clone(),
            changed_folders,
            missed_since,
            Arc::clone(whole_since),
        );
        Self {
            watcher,
            failure,
            reports,
        }
    }

    // The instant since which writes may be unreported once the watch has ended, its failure
    // logged where it ended; `None` while it runs. A watch that ended without telling, its reader
    // of writes gone or its task stopped, may have missed anything.
    fn writes_missed_since(&mut self) -> Option<SystemTime> {
        match self.failure.try_recv() {
            Ok(missed_since) => Some(missed_since),
            Err(TryRecvError::Closed) => Some(UNIX_EPOCH),
            Err(TryRecvError::Empty) => self.watcher.has_finished().then_some(UNIX_EPOCH),
        }
    }
}

/// Where the daemon commits counts, shared by the local watch and each distribution.
#[derive(Clone)]
pub(super) struct DocumentCounts {
    repo_mounts: Arc<RepoMountService>,
    signals: ManagedWorkspaceSignals,
}

impl DocumentCounts {
    /// A rename or replacement can leave the count unchanged. Tell readers on every batch,
    /// and update the sessions list only when a stored count changed.
    pub(super) async fn store(
        &self,
        session_id: SessionId,
        place: Option<&Place>,
        count: u64,
    ) -> bool {
        if let Some(watch) = self.signals.folder_watch.upgrade() {
            watch.managed_change(session_id, place);
        }
        match self
            .repo_mounts
            .record_document_count(session_id, place, count)
            .await
        {
            Ok(holders) => {
                for holder in holders {
                    self.signals.list_feed.refresh_session(holder);
                }
            }
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "a chat's document count could not be stored; it stays as it was"
            ),
        }
        true
    }
}

/// Counts the files at startup and after each change, until the recipient closes.
pub(super) async fn count_documents<F: Future<Output = bool>>(
    workspaces_folder: PathBuf,
    changed_folders: Arc<PendingSessions>,
    mut report: impl FnMut(SessionId, u64) -> F,
) {
    let listed_folder = workspaces_folder.clone();
    match run_on_own_thread("chat folders listing", move || {
        list_chat_folders(&listed_folder)
    })
    .await
    .and_then(|listed| listed)
    {
        Ok(session_ids) => {
            for session_id in session_ids {
                changed_folders.add(session_id);
            }
        }
        Err(error) => tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "the chats' folders could not be listed; each count waits for its folder's next change"
        ),
    }
    loop {
        for session_id in changed_folders.take().await {
            let folder = workspaces_folder.join(session_id.to_string());
            let count = match run_on_own_thread("chat document count", move || count_files(&folder))
                .await
                .and_then(|counted| counted)
            {
                Ok(Some(count)) => count,
                // A folder deleted with its chat counts nothing; its row goes with it.
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "a chat's files could not be counted; its document count stays as it was"
                    );
                    continue;
                }
            };
            if !report(session_id, count).await {
                return;
            }
        }
    }
}

// The session of each chat folder under `workspaces_folder`; none once the folder is gone.
fn list_chat_folders(workspaces_folder: &Path) -> io::Result<Vec<SessionId>> {
    let entries = match std::fs::read_dir(workspaces_folder) {
        Ok(entries) => entries,
        Err(error) if is_missing_entry(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut session_ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if let Some(session_id) = entry
            .file_name()
            .to_str()
            .and_then(|name| SessionId::new(name).ok())
        {
            session_ids.push(session_id);
        }
    }
    Ok(session_ids)
}

// The files in a chat's workspace folder, its `.git` folder aside, without following a link;
// `None` once the folder is gone. An entry that cannot be read is passed over; the folder itself
// failing fails the count.
fn count_files(folder: &Path) -> io::Result<Option<u64>> {
    let walk = WalkBuilder::new(folder)
        .standard_filters(false)
        .follow_links(false)
        .filter_entry(|entry| entry.depth() != 1 || entry.file_name() != OsStr::new(GIT_ENTRY_NAME))
        .build();
    let mut count = 0;
    for walked in walk {
        match walked {
            Ok(entry) => {
                if entry.file_type().is_some_and(|kind| kind.is_file()) {
                    count += 1;
                }
            }
            Err(error) if error.depth().is_none_or(|depth| depth == 0) => {
                if error.io_error().is_some_and(is_missing_entry) {
                    return Ok(None);
                }
                return Err(io::Error::other(error));
            }
            Err(error) => tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "an entry of a chat's workspace could not be read, so the chat's count passes it"
            ),
        }
    }
    Ok(Some(count))
}
