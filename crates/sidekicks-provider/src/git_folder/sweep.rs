//! The sweep of what sandboxed commands left in a repository's git folder and a session's working
//! folder. A session's spawn context, resolved before its process starts, records the leftover
//! names of its common git folder and makes the empty submodule folder where there is none; each
//! provider process the registry records then holds that folder until it exits. A folder no
//! process holds is swept: every recorded name absent at the start that still has a leftover's
//! form is removed, then the record is forgotten. The daemon's start sweeps every folder a record
//! is still kept for, the ends a stop or a crash kept the daemon from seeing. A folder with no
//! record is never swept.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{PinnedProcess, Spawner, entry_identity, find_process_mount};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::git::worktree::reads::own_worktree_record;
use tokio::runtime::Handle;
use tokio::task::JoinError;

use crate::git_folder::distribution::{self, DeferredSweep};
use crate::git_folder::leftovers::{
    LeftoverOutcome, RecordedEntry, leftover_paths, read_entry_facts, sweep_entry,
};
use crate::git_folder::protected_set::{SUBMODULE_FOLDER_NAME, SessionCheckout};
use crate::git_folder::start_record::{
    forget_start_record, read_recorded_git_folders, read_start_record, record_start_entry,
};
use crate::process_identity::ProviderProcessIdentity;
use crate::process_registry::ProviderProcessListener;

/// Why a session's start record was not taken or a folder's sweep did not finish.
#[derive(Debug, thiserror::Error)]
pub enum GitFolderSweepError {
    /// The service inside the distribution could not finish the operation.
    #[error("the distribution could not inspect or sweep Git paths")]
    Distribution(#[from] io::Error),
    /// A name could not be read, made or removed.
    #[error("a name in the git folder could not be read, made or removed: {}", path.display())]
    Entry {
        /// The name.
        path: PathBuf,
        /// The file system's error.
        #[source]
        error: io::Error,
    },
    /// The record could not be read.
    #[error("the git folder's start record could not be read")]
    Read(#[from] StartRecordReadError),
    /// The record could not be written or forgotten.
    #[error("the git folder's start record could not be written")]
    Write(#[from] WriteError),
    /// The blocking task that read or removed the names did not finish.
    #[error("the git folder's names were not read or removed to the end")]
    Join(#[from] JoinError),
}

/// Why a start record could not be read.
#[derive(Debug, thiserror::Error)]
pub enum StartRecordReadError {
    /// The read did not reach a connection.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// SQLite failed the read or a stored value did not read as its type.
    #[error("the start record's read failed")]
    Query(#[from] rusqlite::Error),
}

/// The sweep of every repository's git folder the daemon's sessions run in, which the provider
/// process registry tells of each process it records and each exit.
pub struct GitFolderSweep {
    state: Arc<SweepState>,
    runtime: Handle,
}

// What a sweep reads and writes, and which processes hold which common folder.
struct SweepState {
    spawner: Spawner,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    // Held across a record's taking and a sweep, so neither runs while the other changes a folder.
    folder_work: tokio::sync::Mutex<()>,
    // Taken only for a quick look or change, never across an await.
    holds: Mutex<FolderHolds>,
}

// The folders each session last resolved, which process holds which folder, and the checkouts this
// daemon recorded since their folder's last sweep.
#[derive(Default)]
struct FolderHolds {
    session_folders: HashMap<SessionId, SessionFolders>,
    process_holds: HashMap<SessionId, (u64, PathBuf)>,
    recorded_checkouts: HashSet<SessionFolders>,
    deferred_sweeps: HashSet<PathBuf>,
}

/// Where one session works.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct SessionFolders {
    /// The root of the session's checkout.
    pub(super) working_directory: PathBuf,
    /// The folder shared by all checkouts.
    pub(super) git_common_folder: PathBuf,
}

impl GitFolderSweep {
    /// The sweep over the daemon's store, its sweeps run on the runtime it is built in. Panics when
    /// built outside a tokio runtime.
    pub fn new(
        spawner: Spawner,
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
    ) -> Self {
        Self {
            state: Arc::new(SweepState {
                spawner,
                reads,
                writer,
                folder_work: tokio::sync::Mutex::new(()),
                holds: Mutex::new(FolderHolds::default()),
            }),
            runtime: Handle::current(),
        }
    }

    /// Notes that `session_id` works in `working_directory`, whose repository's common git folder
    /// is `git_common_folder`, and, where this daemon has not recorded that folder since its last
    /// sweep, records its leftover names, then makes the empty submodule folder where there is
    /// none. Called as a spawn's context is resolved, before the session's process starts, so
    /// before its first command; a process the registry records then holds the folder. Fails as
    /// the reads, the write or the folder's making fail.
    pub async fn record_session_start(
        &self,
        session_id: SessionId,
        working_directory: &Path,
        git_common_folder: &Path,
    ) -> Result<(), GitFolderSweepError> {
        let folders = SessionFolders {
            working_directory: working_directory.to_path_buf(),
            git_common_folder: git_common_folder.to_path_buf(),
        };
        lock(&self.state.holds)
            .session_folders
            .insert(session_id, folders.clone());
        self.state.ensure_record(&folders).await
    }

    /// Sweeps every common git folder a record is still kept for and no process holds: the ends of
    /// sessions a stop or a crash kept the daemon from seeing. Run at the daemon's start, once the
    /// children a former run left are ended and before any session starts. Each failure is logged,
    /// and its record kept for the next start.
    pub async fn sweep_unseen_ends(&self) {
        let folders = self
            .state
            .reads
            .read(ReadLength::Short, |connection| {
                read_recorded_git_folders(connection).map_err(StartRecordReadError::from)
            })
            .await;
        let folders = match folders {
            Ok(folders) => folders,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the git folders' start records could not be read, so none was swept"
                );
                return;
            }
        };
        for folder in folders {
            self.state.sweep_or_defer(folder).await;
        }
    }

    // Takes the record of the folder `session_id` resolved, on a task of its own, where this
    // daemon has not recorded it since its last sweep; a failure is logged.
    fn ensure_record_later(&self, session_id: SessionId, folders: SessionFolders) {
        let state = Arc::clone(&self.state);
        self.runtime.spawn(async move {
            if let Err(error) = state.ensure_record(&folders).await {
                tracing::warn!(
                    %session_id,
                    git_common_folder = %folders.git_common_folder.display(),
                    error = &error as &(dyn Error + 'static),
                    "a git folder's start record was not taken, so nothing a sandbox leaves in it \
                     is removed"
                );
            }
        });
    }

    // Sweeps `folder` on a task of its own where no process holds it once the task runs.
    fn sweep_later(&self, folder: PathBuf) {
        let state = Arc::clone(&self.state);
        self.runtime.spawn(async move {
            state.sweep_or_defer(folder).await;
        });
    }
}

impl ProviderProcessListener for GitFolderSweep {
    /// Holds the folder `session_id` last resolved for `identity`, letting go of any earlier
    /// process's hold, whose folder is swept where nothing holds it any longer; takes the folder's
    /// record again where a sweep forgot it since the resolve. A session that resolved no folder
    /// holds none.
    fn process_started(&self, session_id: SessionId, identity: ProviderProcessIdentity) {
        let mut holds = lock(&self.state.holds);
        // Each spawn resolves its context first, so the entry is taken, not kept.
        let folders = holds.session_folders.remove(&session_id);
        let earlier = match &folders {
            Some(folders) => holds.process_holds.insert(
                session_id,
                (identity.spawn_sequence, folders.git_common_folder.clone()),
            ),
            None => holds.process_holds.remove(&session_id),
        };
        let left_folder = earlier
            .map(|(_, folder)| folder)
            .filter(|folder| !holds.is_held(folder));
        let needs_record = folders
            .as_ref()
            .filter(|folders| !holds.recorded_checkouts.contains(folders))
            .cloned();
        drop(holds);
        if let Some(folder) = left_folder {
            self.sweep_later(folder);
        }
        if let Some(folders) = needs_record {
            self.ensure_record_later(session_id, folders);
        }
    }

    /// Lets go of `identity`'s hold and sweeps its folder where nothing holds it any longer; an
    /// exit of a process that holds nothing changes nothing.
    fn process_ended(&self, session_id: SessionId, identity: ProviderProcessIdentity) {
        let mut holds = lock(&self.state.holds);
        let is_this_process = holds
            .process_holds
            .get(&session_id)
            .is_some_and(|(spawn_sequence, _)| *spawn_sequence == identity.spawn_sequence);
        if !is_this_process {
            return;
        }
        let left_folder = holds
            .process_holds
            .remove(&session_id)
            .map(|(_, folder)| folder)
            .filter(|folder| !holds.is_held(folder));
        drop(holds);
        if let Some(folder) = left_folder {
            self.sweep_later(folder);
        }
    }
}

impl SweepState {
    // Records the leftover names of `folders`, each name's first record winning, and makes the
    // empty submodule folder, where this daemon has not recorded that checkout since its folder's
    // last sweep. Each checkout is recorded, since a linked worktree's own names are its alone.
    async fn ensure_record(&self, folders: &SessionFolders) -> Result<(), GitFolderSweepError> {
        let _folder_work = self.folder_work.lock().await;
        let git_common_folder = folders.git_common_folder.as_path();
        if lock(&self.holds).recorded_checkouts.contains(folders) {
            return Ok(());
        }
        let (entries, guest) = match distribution::guest(git_common_folder)? {
            Some((place, common)) => {
                let (entries, stream) = distribution::inspect(
                    &self.spawner,
                    &place,
                    common,
                    &folders.working_directory,
                )
                .await?;
                (entries, Some(stream))
            }
            None => (read_entries(folders).await?, None),
        };
        let statements = entries
            .iter()
            .map(|entry| record_start_entry(git_common_folder, entry))
            .collect();
        self.writer.write(statements).await?;
        if let Some(mut stream) = guest {
            // Only now may the guest create a directory that the sweep will remove again.
            stream.reply(&()).await?;
            stream.read_reply::<()>().await?;
        } else {
            make_modules(git_common_folder).await?;
        }
        lock(&self.holds).recorded_checkouts.insert(folders.clone());
        Ok(())
    }

    // Wait for mounts or a sleeping distribution without holding the database, the folder lock
    // or daemon startup. One waiter per folder rechecks the whole set after each change.
    async fn sweep_or_defer(self: &Arc<Self>, folder: PathBuf) {
        let Some(mut deferred) = self.sweep_if_unheld(&folder).await else {
            return;
        };
        if !lock(&self.holds).deferred_sweeps.insert(folder.clone()) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let ready = deferred.wait().await;
                let Some(state) = weak.upgrade() else {
                    return;
                };
                if let Err(error) = ready {
                    tracing::warn!(%error, "could not wait to resume a Git folder sweep");
                    lock(&state.holds).deferred_sweeps.remove(&folder);
                    return;
                }
                let Some(next) = state.sweep_if_unheld(&folder).await else {
                    lock(&state.holds).deferred_sweeps.remove(&folder);
                    return;
                };
                deferred = next;
            }
        });
    }

    // Sweeps where no provider holds the folder, returning a holder to wait on if still mounted.
    async fn sweep_if_unheld(&self, folder: &Path) -> Option<DeferredSweep> {
        let _folder_work = self.folder_work.lock().await;
        if lock(&self.holds).is_held(folder) {
            return None;
        }
        match self.sweep_folder(folder).await {
            Ok(holding) => holding,
            Err(error) => {
                tracing::warn!(
                    git_common_folder = %folder.display(),
                    error = &error as &(dyn Error + 'static),
                    "a git folder's leftovers were not all removed"
                );
                None
            }
        }
    }

    // Removes what the record of `folder` lets go, inner names first, then forgets the record;
    // a folder with no record removes nothing and is logged. A record any of whose removals
    // failed is kept, so the next start tries again. The caller holds the folder work.
    async fn sweep_folder(
        &self,
        folder: &Path,
    ) -> Result<Option<DeferredSweep>, GitFolderSweepError> {
        let read_folder = folder.to_path_buf();
        let record = self
            .reads
            .read(ReadLength::Short, move |connection| {
                read_start_record(connection, &read_folder).map_err(StartRecordReadError::from)
            })
            .await?;
        if record.is_empty() {
            tracing::warn!(
                git_common_folder = %folder.display(),
                "a git folder has no start record, so nothing a sandbox left in it is removed"
            );
            return Ok(None);
        }
        let mounted = match distribution::guest(folder)? {
            Some((place, common)) => {
                distribution::sweep(&self.spawner, &place, common, record).await?
            }
            None => sweep_entries(folder.to_owned(), record)
                .await?
                .map(DeferredSweep::Local),
        };
        if mounted.is_none() {
            self.writer.write(vec![forget_start_record(folder)]).await?;
            lock(&self.holds)
                .recorded_checkouts
                .retain(|recorded| recorded.git_common_folder != folder);
        }
        Ok(mounted)
    }
}

/// Reads the original entries in the filesystem that owns the checkout.
pub(super) async fn read_entries(
    folders: &SessionFolders,
) -> Result<Vec<RecordedEntry>, GitFolderSweepError> {
    let git_common_folder = folders.git_common_folder.as_path();
    let worktree_record = read_worktree_record(folders).await?;
    let paths = leftover_paths(
        git_common_folder,
        worktree_record.as_deref(),
        &folders.working_directory,
    );
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .map(|path| {
                let read = read_entry_facts(&path);
                match read {
                    Ok(facts_at_start) => Ok(RecordedEntry {
                        path,
                        facts_at_start,
                    }),
                    Err(error) => Err(GitFolderSweepError::Entry { path, error }),
                }
            })
            .collect::<Result<Vec<_>, _>>()
    })
    .await?
}

/// Creates the directory for the protected submodule mount once the start record is durable.
pub(super) async fn make_modules(git_common_folder: &Path) -> Result<(), GitFolderSweepError> {
    let submodule_folder = git_common_folder.join(SUBMODULE_FOLDER_NAME);
    tokio::task::spawn_blocking(move || {
        let made = std::fs::create_dir(&submodule_folder);
        match made {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists
                    && entry_identity(&submodule_folder).is_ok_and(|entry| entry.is_folder) =>
            {
                Ok(())
            }
            Err(error) => Err(GitFolderSweepError::Entry {
                path: submodule_folder,
                error,
            }),
        }
    })
    .await?
}

/// Removes recorded placeholders, or returns a process whose mounts must be released first.
pub(super) async fn sweep_entries(
    swept_folder: PathBuf,
    mut record: Vec<RecordedEntry>,
) -> Result<Option<PinnedProcess>, GitFolderSweepError> {
    record.sort_by_key(|entry| Reverse(entry.path.components().count()));
    tokio::task::spawn_blocking(move || {
        let paths = record
            .iter()
            .filter(|entry| entry.facts_at_start.is_none())
            .map(|entry| entry.path.as_path())
            .chain(std::iter::once(swept_folder.as_path()));
        // A provider exit says nothing about an orphan's mounts or another sandbox. Removing
        // a mount target can detach it there, so retain the record while it may still be bound.
        if let Some(process) =
            find_process_mount(paths).map_err(|error| GitFolderSweepError::Entry {
                path: swept_folder.clone(),
                error,
            })?
        {
            tracing::debug!(folder = %swept_folder.display(), "a sandbox still holds a mount");
            return Ok::<_, GitFolderSweepError>(Some(process));
        }
        let mut failures = Vec::new();
        for entry in record {
            match sweep_entry(&entry, &swept_folder) {
                Ok(LeftoverOutcome::NotLeftover) => tracing::debug!(
                    path = %entry.path.display(),
                    "a leftover's name holds content, so it is kept"
                ),
                Ok(
                    LeftoverOutcome::ExistedAtStart
                    | LeftoverOutcome::Gone
                    | LeftoverOutcome::Removed,
                ) => {}
                Err(error) => failures.push(GitFolderSweepError::Entry {
                    path: entry.path,
                    error,
                }),
            }
        }
        let mut failures = failures.into_iter();
        if let Some(first) = failures.next() {
            // The caller logs the first failure.
            for later in failures {
                tracing::warn!(
                    error = &later as &(dyn Error + 'static),
                    "a git folder's leftover was not removed"
                );
            }
            return Err(first);
        }
        Ok(None)
    })
    .await?
}

impl FolderHolds {
    // Whether any process holds `folder`.
    fn is_held(&self, folder: &Path) -> bool {
        self.process_holds
            .values()
            .any(|(_, held)| held.as_path() == folder)
    }
}

// The session's own record under the common folder, in a linked worktree; `None` in the
// repository's own checkout.
async fn read_worktree_record(
    folders: &SessionFolders,
) -> Result<Option<PathBuf>, GitFolderSweepError> {
    let working_directory = folders.working_directory.clone();
    let git_common_folder = folders.git_common_folder.clone();
    let checkout = tokio::task::spawn_blocking(move || {
        SessionCheckout::read(&working_directory, &git_common_folder)
    })
    .await?;
    let git_entry = folders.working_directory.join(GIT_ENTRY_NAME);
    match checkout {
        Ok(SessionCheckout::RepositoryCheckout) => Ok(None),
        Ok(SessionCheckout::LinkedWorktree) => {
            own_worktree_record(&git_entry, &folders.git_common_folder)
                .await
                .map_err(|error| GitFolderSweepError::Entry {
                    path: git_entry,
                    error,
                })
        }
        Err(error) => Err(GitFolderSweepError::Entry {
            path: git_entry,
            error,
        }),
    }
}
