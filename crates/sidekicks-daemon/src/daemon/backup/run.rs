//! A backup copies and checks the database, brings the mirror up to date, then
//! publishes the manifest under the destination lock. Pruning and truncating the
//! write-ahead log follow publication. A failure is recorded on the service session.
//!
//! A manual request bypasses the automatic switch and idle wait. It joins a
//! queued or starting run until copying begins, then queues its own.

use std::error::Error;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures::future::BoxFuture;
use rusqlite::{Connection, OpenFlags};
use sidekicks_contracts::daemon::backup::{
    BACKUP_DATABASE_FILE_NAME, BACKUP_DEFAULT_FOLDER_NAME, BACKUP_LABEL_MAX_LEN, BackupId,
    BackupLastRun, BackupManifest, BackupManifestError, DaemonBackupCompletedPayload,
    DaemonBackupFailedPayload, read_backup_manifest,
};
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::event::envelope::{DAEMON_SCOPE_SENTINEL_SESSION_ID, EventOccurredAt};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::machine::settings::BackupSettings;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_ipc::stream::latest_value::{LatestValueOutlet, LatestValueOutlets};
use sidekicks_platforms::{
    entry_identity, file_facts_of, flush_file, flush_folder, rename_without_replacing,
};
use sidekicks_recovery::database_file::restore::verify_backup_snapshot;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::atomic_write::{AtomicWriteError, write_and_flush};
use sidekicks_std::file::manifest::manifest_reader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::budget::{
    BudgetTerm, JobBudget, JobWorkload, MeteredJobOutcome, run_blocking,
};
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::backup_mirror::{
    LiveGitFolders, MIRROR_FOLDER_NAME, MIRROR_ROOTS_FILE_NAME, MirrorError, MirrorFolder,
    MirrorRoot, mirror_roots, prepare_mirror_folder,
};
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::data_folder::transfer::MoveMarker;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::wal_truncation::WriteAheadLogTruncation;
use sidekicks_store::database::writer::backup::BackupCopy;
use sidekicks_store::database::writer::jobs::StoreWorkUnit;
use sidekicks_store::database::writer::{DatabaseWriter, MaintenanceError};
use sidekicks_store::events::log_service::{EventLogAppendOptions, EventLogService};
use sidekicks_store::events::session::appender::{SessionEventDraft, UnsequencedEventEnvelope};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_store::machine::local::{LocalMachineError, read_local_machine};
use tokio_util::sync::CancellationToken;

use crate::daemon::backup::roots::MirrorSources;
use crate::daemon::backup::run::publication::{
    CheckedCopy, Destination, Publication, WritingBackup, prune, published_file,
};
use crate::daemon::backup::run::request::{JoinedRequests, Requests};
use crate::daemon::machine_settings::file::{MachineSettingsFile, MachineSettingsFileError};

mod daily;
pub(super) mod publication;
mod request;

/// The lock file in the backups folder a run holds while it writes there.
pub(crate) use sidekicks_recovery::database_file::restore::source::BACKUP_LOCK_FILE_NAME;

/// Only the last-run statement is cached in the live pool. Mirror sources use the copy.
pub(crate) const BACKUP_STATEMENT_CAPACITY: usize = 1;

/// A run's processor budget, and a repack's, since a `VACUUM` copies the store too: one second
/// per 256 MiB of store.
pub(crate) const BACKUP_BUDGET: JobBudget<StoreWorkUnit> = JobBudget::new(&[BudgetTerm {
    figure: Duration::from_secs(1),
    per: 256 * 1024 * 1024,
    unit: StoreWorkUnit::Bytes,
}]);

// A file holding a new backup's own files, owner-only.
pub(super) const BACKUP_FILE_MODE: u32 = 0o600;

static LAST_RUN_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "SELECT type, occurred_at, payload, id FROM session_events
         WHERE session_id = ?1 AND type IN ('{}', '{}', ?2)
         ORDER BY sequence DESC LIMIT 1",
        SessionEventType::DaemonBackupCompleted.as_str(),
        SessionEventType::DaemonBackupFailed.as_str(),
    )
});

/// What asked for a run, weakest first: a request joining a queued run keeps the stronger.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum BackupTrigger {
    /// The daily run.
    Daily,
    /// The run after a `Delete old data` that removed something.
    AfterPurge,
    /// `Back up now`.
    Now,
}

/// The versions each manifest records about the service that wrote it; the computer's name is read
/// at each run, so a rename reaches the next manifest.
pub(crate) struct BackupManifestFacts {
    /// The app's version.
    pub(crate) app_version: ReleaseVersion,
    /// The service's version.
    pub(crate) service_version: ReleaseVersion,
}

/// Reads the files and folders the mirror keeps, as they stand at the run.
pub(crate) type MirrorRootsReader = Arc<
    dyn Fn(Arc<MirrorSources>) -> BoxFuture<'static, io::Result<Vec<MirrorRoot>>> + Send + Sync,
>;

/// What the runs read and write through.
pub(crate) struct BackupDeps {
    /// Serializes the final manifest with local changes of session ownership.
    pub(crate) move_marker: MoveMarker,
    /// The daemon's channels to the distributions where sessions work.
    pub(crate) spawner: sidekicks_platforms::Spawner,
    /// The writer whose connection copies the database.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The log the runs' events land in, on the service's own session.
    pub(crate) event_log: Arc<EventLogService>,
    /// The read pool the last run and this machine's name are read through.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The write-ahead log's truncation, run once a copy completes.
    pub(crate) truncation: Arc<WriteAheadLogTruncation>,
    /// The settings file holding `Back up automatically` and `Back up to`.
    pub(crate) settings: Arc<MachineSettingsFile>,
    /// The person's home folder, which holds the service's data folder and every place the mirror
    /// keeps.
    pub(crate) home_folder: PathBuf,
    /// The files and folders the mirror keeps.
    pub(crate) read_mirror_roots: MirrorRootsReader,
    /// The holds and checks the mirror asks of each git folder it copies.
    pub(crate) git_folders: Arc<dyn LiveGitFolders>,
    /// The versions each manifest records.
    pub(crate) manifest_facts: BackupManifestFacts,
}

/// Why a run did not write a backup.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BackupRunError {
    /// The settings file did not read.
    #[error("the backup settings could not be read")]
    Settings(#[from] MachineSettingsFileError),
    /// This machine's row, which holds the computer's name, did not read.
    #[error("the computer's name could not be read")]
    LocalMachine(#[source] LocalMachineError),
    /// This machine has no row, so there is no computer's name to label the backup.
    #[error("the computer's name is not recorded")]
    NoLocalMachine,
    /// The computer's name is blank or holds a NUL, so it cannot label a backup.
    #[error("the computer's name cannot label a backup")]
    ComputerName(#[source] TextError),
    /// The backups folder or a backup's file could not be made, written or removed.
    #[error("the backups folder could not be written at {}", path.display())]
    Folder {
        /// Where.
        path: PathBuf,
        /// The system's failure.
        #[source]
        source: io::Error,
    },
    /// Another service holds the backups folder's lock.
    #[error("another service is writing backups to {}", folder.display())]
    FolderHeld {
        /// The backups folder.
        folder: PathBuf,
    },
    /// The writer refused or failed the copy.
    #[error("the database could not be copied")]
    Copy(#[source] MaintenanceError),
    /// The copy's steps met a lock for ten minutes running.
    #[error("the copy stopped: {0}")]
    HeldByLock(&'static str),
    /// The copy cannot be restored on its own.
    #[error(transparent)]
    Unusable(Box<dyn Error + Send + Sync>),
    /// SQLite failed the copy's check.
    #[error("the database's copy could not be checked")]
    Check(#[source] rusqlite::Error),
    /// The mirror's files did not read.
    #[error("the files kept beside the database could not be listed")]
    MirrorRoots(#[source] io::Error),
    /// The mirror did not finish.
    #[error(transparent)]
    Mirror(#[from] MirrorError),
    /// A manifest or the mirror's list did not write.
    #[error(transparent)]
    Write(#[from] AtomicWriteError),
    /// The list of the mirror's roots did not serialize.
    #[error("the mirror's list could not be written")]
    MirrorList(#[source] serde_json::Error),
    /// A blocking step ended before it finished.
    #[error("a step of the backup ended before it finished")]
    Interrupted(#[source] tokio::task::JoinError),
}

/// Why the last run could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BackupLastRunError {
    /// SQLite failed the read, or a row did not read as a run's event.
    #[error("the last backup run could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

type MirrorInputs = (Arc<CheckedCopy>, Arc<MirrorSources>, Arc<MirrorFolder>);

// One written backup, and the writer thread's count of writes at the last step of the copy.
struct WrittenBackup {
    backup_id: BackupId,
    published: Arc<Publication>,
    total_bytes: SafeInt<0>,
    copied_through: u64,
}

// The committed position and the destination it covers are one decision.
#[derive(Clone)]
struct LastCopy {
    through: u64,
    published: Arc<Publication>,
}

/// Only the implicit default may be created when missing.
pub(super) struct BackupFolderSelection {
    /// The selected native folder.
    pub(super) path: PathBuf,
    /// Whether the settings leave the destination unset.
    pub(super) is_default: bool,
}

/// The service's backups: the runs, the request that joins a queued one, and the daily schedule.
pub(crate) struct Backups {
    deps: BackupDeps,
    requests: Arc<Mutex<Requests>>,
    last_copy: Mutex<Option<LastCopy>>,
    listeners: Mutex<LatestValueOutlets<EmptyPayload>>,
}

impl Backups {
    /// The backups over `deps`.
    pub(crate) fn new(deps: BackupDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            requests: Arc::default(),
            last_copy: Mutex::new(None),
            listeners: Mutex::default(),
        })
    }

    /// The backups folder `Back up to` names, or the default one in the data folder. Fails when
    /// the settings file does not read.
    pub(super) async fn folder(&self) -> Result<BackupFolderSelection, MachineSettingsFileError> {
        configured_folder(&self.deps.settings, &self.deps.home_folder).await
    }

    /// The service's data folder.
    pub(crate) fn data_folder(&self) -> PathBuf {
        data_folder(&self.deps.home_folder)
    }

    /// Signals on attachment, recorded outcomes and quiet-day expiry until detachment.
    pub(crate) fn follow(
        self: &Arc<Self>,
        outlet: LatestValueOutlet<EmptyPayload>,
    ) -> impl FnOnce() + Send + use<> {
        let id = {
            let mut listeners = lock(&self.listeners);
            outlet.send(EmptyPayload {});
            listeners.attach(outlet)
        };
        let backups = Arc::clone(self);
        move || lock(&backups.listeners).detach(id)
    }

    /// Preserve the last recorded backup time for daily scheduling across a restore.
    pub(crate) async fn read_last_run(&self) -> Result<Option<BackupLastRun>, BackupLastRunError> {
        self.deps
            .reads
            .read(ReadLength::Short, |connection| {
                read_last_run(connection, None)
            })
            .await
    }

    /// The current installation's run history begins after the most recent restore.
    pub(super) async fn read_current_run(
        &self,
    ) -> Result<Option<BackupLastRun>, BackupLastRunError> {
        self.deps
            .reads
            .read(ReadLength::Short, |connection| {
                read_last_run(connection, Some(SessionEventType::DaemonBackupRestored))
            })
            .await
    }

    // One run for `trigger`, or a stronger request that joined it: skipped while the switch is off
    // unless it is `Back up now`, and the daily one when nothing committed since the last copy.
    // Requests join it until its copy begins, or until it ends when it never copies. A run that
    // fails records why and keeps every backup; only a failed record fails the job. Answers the
    // store it copied when it wrote a backup.
    async fn run(
        &self,
        trigger: BackupTrigger,
        stop: &CancellationToken,
    ) -> MeteredJobOutcome<StoreWorkUnit> {
        let joined = JoinedRequests::new(self, trigger);
        let commits = self.deps.writer.follow_commits();
        let written = async {
            let settings = self.deps.settings.read().await?.settings.backup;
            let skipped =
                joined.release_if(|trigger| trigger != BackupTrigger::Now && !settings.automatic);
            if skipped {
                return Ok(None);
            }
            let folder = backup_folder_of(&settings, &self.deps.home_folder);
            self.write_backup(&folder, stop, &joined, trigger).await
        }
        .await;
        let _joined = joined.release();
        let mut copied = None;
        let event = match written {
            Ok(None) => return Ok(None),
            Ok(Some(written)) => {
                self.deps.truncation.request();
                copied = Some((
                    written.copied_through,
                    written.total_bytes.get(),
                    written.published,
                ));
                SessionEvent::DaemonBackupCompleted(DaemonBackupCompletedPayload {
                    backup_id: written.backup_id,
                    total_bytes: written.total_bytes,
                })
            }
            Err(failure) => {
                tracing::warn!(
                    error = &failure as &(dyn Error + 'static),
                    "the backup did not finish; the next run tries again"
                );
                let message = describe_error(&failure);
                SessionEvent::DaemonBackupFailed(DaemonBackupFailedPayload {
                    message: FreeFormText::new(
                        cut_to_code_points(&message, ERROR_MESSAGE_MAX_LEN).to_owned(),
                    )
                    .expect("a failure's description is text without NUL"),
                })
            }
        };
        self.record(&event).await?;
        lock(&self.listeners).send(&EmptyPayload {});
        let Some((copied_through, total_bytes, published)) = copied else {
            return Ok(None);
        };
        // Ignore only our own completion. Other requests committed in the same
        // transaction as this event must still trigger the next daily copy.
        let recorded = commits.borrow().writes;
        let holds = if recorded == copied_through + 1 {
            recorded
        } else {
            copied_through
        };
        *lock(&self.last_copy) = Some(LastCopy {
            through: holds,
            published,
        });
        Ok(Some(JobWorkload::of(StoreWorkUnit::Bytes, total_bytes)))
    }

    // Keep checking expiry on quiet days. If the destination or the last
    // generation changed, take a new copy before considering any removals.
    // Recheck both the writer and a possible manual request after the disk read.
    async fn unchanged(
        &self,
        folder: &Path,
        joined: &JoinedRequests,
        destination: &Arc<Destination>,
    ) -> Result<bool, BackupRunError> {
        let Some(last) = lock(&self.last_copy).clone() else {
            return Ok(false);
        };
        let commits = self.deps.writer.follow_commits();
        if last.through != commits.borrow().writes || last.published.folder.parent() != Some(folder)
        {
            return Ok(false);
        }
        let published = Arc::clone(&last.published);
        let checked = Arc::clone(destination);
        if let Err(error) = run_blocking(move || published.verify(&checked))
            .await
            .map_err(BackupRunError::Interrupted)?
        {
            tracing::info!(
                error = &error as &(dyn Error + 'static),
                "the last backup needs a fresh copy"
            );
            return Ok(false);
        }
        if !joined.release_if(|strongest| {
            strongest == BackupTrigger::Daily && last.through == commits.borrow().writes
        }) {
            return Ok(false);
        }
        tracing::info!("the daily backup skipped an unchanged store");
        if prune(Arc::clone(destination), last.published, false)
            .await
            .map_err(at(folder))?
        {
            lock(&self.listeners).send(&EmptyPayload {});
        }
        Ok(true)
    }

    // A skipped or stopped run returns `None`. An unchanged daily run still
    // expires old copies. Keep the folder locked through pruning or cleanup.
    async fn write_backup(
        &self,
        selection: &BackupFolderSelection,
        stop: &CancellationToken,
        joined: &Arc<JoinedRequests>,
        trigger: BackupTrigger,
    ) -> Result<Option<WrittenBackup>, BackupRunError> {
        let folder = &selection.path;
        let locked_folder = folder.clone();
        let is_default = selection.is_default;
        let data = self.data_folder();
        let destination = run_blocking(move || Destination::open(&data, locked_folder, is_default))
            .await
            .map_err(BackupRunError::Interrupted)??;
        if stop.is_cancelled() {
            return Ok(None);
        }
        if trigger == BackupTrigger::Daily && self.unchanged(folder, joined, &destination).await? {
            return Ok(None);
        }
        let computer_name = self.read_computer_name().await?;
        let id = mint_uuid_v7().to_string();
        let parent = Arc::clone(&destination);
        let name = id.clone();
        let (active, held) = run_blocking(move || parent.begin(&name))
            .await
            .map_err(BackupRunError::Interrupted)?
            .map_err(at(folder))?;
        let written = self
            .fill_backup(&active, held, id, computer_name, stop, joined)
            .await;
        if let Ok(Some(copy)) = &written {
            if let Err(failure) = prune(destination, Arc::clone(&copy.published), true).await {
                tracing::warn!(
                    error = &failure as &(dyn Error + 'static),
                    "the backups no day or week keeps could not all be pruned"
                );
            }
        } else if let Err(failure) = run_blocking(move || active.abandon())
            .await
            .map_err(BackupRunError::Interrupted)?
        {
            tracing::warn!(
                error = &failure as &(dyn Error + 'static),
                "the unfinished backup's folder could not be removed"
            );
        }
        written
    }

    // Copy and check the database, bring the mirror level and publish the manifest.
    // On cancellation the writer answers before the job may remove the staged file.
    async fn fill_backup(
        &self,
        active: &Arc<WritingBackup>,
        held: Arc<File>,
        id: String,
        computer_name: FreeFormText<BACKUP_LABEL_MAX_LEN>,
        stop: &CancellationToken,
        joined: &Arc<JoinedRequests>,
    ) -> Result<Option<WrittenBackup>, BackupRunError> {
        let staged = active.staged_path();
        let copy = self
            .deps
            .writer
            .backup(
                joined.destination(staged.clone(), Arc::clone(active), Arc::clone(&held)),
                stop.clone(),
            )
            .await
            .map_err(BackupRunError::Copy)?;
        let trigger = joined.release();
        let copied_through = match copy {
            BackupCopy::Copied { copied_through, .. } => copied_through,
            BackupCopy::HeldByLock(lock) => {
                return Err(BackupRunError::HeldByLock(lock.describe()));
            }
            BackupCopy::Destination(error) => return Err(at(&staged)(error)),
            BackupCopy::Stopped => return Ok(None),
        };
        let home = self.deps.home_folder.clone();
        let checking = Arc::clone(active);
        let (checked, sources, mirror) =
            run_blocking(move || check_and_place(checking, &home, &staged, held))
                .await
                .map_err(BackupRunError::Interrupted)??;
        // Reconcile interrupted moves before touching the mirror. Let moves
        // proceed during the copy, then check this same database again.
        drop(checked.hold_owners(&self.deps).await?);
        let total_bytes = SafeInt::new(checked.size())
            .ok_or_else(|| at(&active.folder)(io::ErrorKind::FileTooLarge.into()))?;
        let roots = (self.deps.read_mirror_roots)(Arc::clone(&sources))
            .await
            .map_err(BackupRunError::MirrorRoots)?;
        let mirrored_folder = Arc::clone(&mirror);
        let mirrored_roots = roots.clone();
        let home = self.deps.home_folder.clone();
        let git_folders = Arc::clone(&self.deps.git_folders);
        let mirror_stop = stop.clone();
        let selected = Arc::clone(&checked);
        let mirrored = run_blocking(move || {
            mirror_roots(
                &mirrored_folder,
                || selected.verify(),
                &home,
                &mirrored_roots,
                &*git_folders,
                &mirror_stop,
            )
        })
        .await
        .map_err(BackupRunError::Interrupted)?;
        let report = match mirrored {
            Ok(report) => report,
            Err(MirrorError::Stopped) => return Ok(None),
            Err(failure) => return Err(failure.into()),
        };
        for folder in &report.skipped_folders {
            tracing::warn!(
                folder = %folder.display(),
                "a folder was not copied whole this run, so its last copy is kept"
            );
        }
        tracing::info!(
            copied_files = report.copied_files,
            copied_bytes = report.copied_bytes,
            removed_entries = report.removed_entries,
            skipped_folders = report.skipped_folders.len(),
            "the backup's mirror was brought level"
        );
        let roots_list = serde_json::to_vec(&roots).map_err(BackupRunError::MirrorList)?;
        let roots_file = mirror.path().join(MIRROR_ROOTS_FILE_NAME);
        let listing = Arc::clone(&checked);
        run_blocking(move || {
            listing.verify().map_err(at(&listing.active.folder))?;
            mirror.verify().map_err(at(mirror.path()))?;
            write_and_flush(&roots_file, &roots_list, BACKUP_FILE_MODE)
                .map_err(BackupRunError::Write)
        })
        .await
        .map_err(BackupRunError::Interrupted)??;
        let distribution_parts = super::distribution::backup(
            &self.deps.spawner,
            Arc::clone(&checked),
            sources,
            trigger,
            stop,
        )
        .await
        .map_err(BackupRunError::MirrorRoots)?;
        if stop.is_cancelled() {
            return Ok(None);
        }
        let backup_id = BackupId::new(id).expect("a minted id is text within a backup id's cap");
        let facts = &self.deps.manifest_facts;
        let manifest = BackupManifest {
            backup_id: backup_id.clone(),
            taken_at: WireInstant::now(),
            app_version: facts.app_version.clone(),
            service_version: facts.service_version.clone(),
            total_bytes,
            computer_name,
            distribution_parts,
        };
        let hold = checked.hold_owners(&self.deps).await?;
        if stop.is_cancelled() {
            return Ok(None);
        }
        let published = run_blocking(move || checked.publish(&manifest, hold))
            .await
            .map_err(BackupRunError::Interrupted)?
            .map_err(at(&active.folder))?;
        Ok(Some(WrittenBackup {
            backup_id,
            published,
            total_bytes,
            copied_through,
        }))
    }

    // This machine's name as its row holds it now, cut to [`BACKUP_LABEL_MAX_LEN`] code points.
    async fn read_computer_name(
        &self,
    ) -> Result<FreeFormText<BACKUP_LABEL_MAX_LEN>, BackupRunError> {
        let machine = read_local_machine(&self.deps.reads)
            .await
            .map_err(BackupRunError::LocalMachine)?
            .ok_or(BackupRunError::NoLocalMachine)?;
        FreeFormText::new(cut_to_code_points(&machine.name, BACKUP_LABEL_MAX_LEN).to_owned())
            .map_err(BackupRunError::ComputerName)
    }

    // Appends `event` on the service's own session.
    async fn record(&self, event: &SessionEvent) -> Result<(), Box<dyn Error + Send + Sync>> {
        let draft = SessionEventDraft::of_session(*DAEMON_SCOPE_SENTINEL_SESSION_ID, event)?;
        let envelope = UnsequencedEventEnvelope::new(
            draft,
            EventOccurredAt::now(),
            None,
            None,
            SESSION_EVENT_VERSION.clone(),
        );
        self.deps
            .event_log
            .append(envelope, EventLogAppendOptions::default())
            .await?;
        Ok(())
    }
}

/// The versions each manifest records: the service's release `version`, which one release ships
/// as both the app's and the service's.
pub(crate) fn backup_manifest_facts(version: ReleaseVersion) -> BackupManifestFacts {
    BackupManifestFacts {
        app_version: version.clone(),
        service_version: version,
    }
}

/// The backups folder `Back up to` names in `settings`, or the default one in the data folder under
/// `home_folder`; the start reads it before the database file opens, for the repair. Fails when
/// the settings file does not read.
pub(crate) async fn backup_folder(
    settings: &MachineSettingsFile,
    home_folder: &Path,
) -> Result<PathBuf, MachineSettingsFileError> {
    Ok(backup_folder_of(&settings.read().await?.settings.backup, home_folder).path)
}

/// Read the configured destination, retaining whether its absence is normal on first use.
pub(super) async fn configured_folder(
    settings: &MachineSettingsFile,
    home_folder: &Path,
) -> Result<BackupFolderSelection, MachineSettingsFileError> {
    Ok(backup_folder_of(
        &settings.read_without_repair().await?.backup,
        home_folder,
    ))
}

fn backup_folder_of(backup: &BackupSettings, home_folder: &Path) -> BackupFolderSelection {
    BackupFolderSelection {
        path: backup.folder.as_ref().map_or_else(
            || default_backup_folder(home_folder),
            |folder| PathBuf::from(folder.as_str()),
        ),
        is_default: backup.folder.is_none(),
    }
}

/// The backups folder used when `Back up to` names none: the default one in the data folder under
/// `home_folder`.
pub(crate) fn default_backup_folder(home_folder: &Path) -> PathBuf {
    data_folder(home_folder).join(BACKUP_DEFAULT_FOLDER_NAME)
}

/// The backups in `folder` whose manifest reads, with when each was taken, read on the calling
/// thread; a folder without one is no backup and is passed over. Fails when the folder or a
/// manifest's file does not read.
pub(super) fn read_backups(
    folder: &Path,
    stop: Option<&CancellationToken>,
) -> io::Result<Vec<(PathBuf, BackupManifest)>> {
    let mut backups = Vec::new();
    visit_backups(folder, BackupScan::Browse(stop), |path, manifest| {
        if let Some(manifest) = manifest {
            backups.push((path, manifest));
        }
        Ok(())
    })?;
    Ok(backups)
}

// Browsing accepts imported copies without a marker. Retention must scan only our own
// generations, independently of how much can be sent to the window.
#[derive(Clone, Copy)]
enum BackupScan<'a> {
    Browse(Option<&'a CancellationToken>),
    Retention,
}

/// Bound both a walk for measurement and a scan of the destination's immediate children.
pub(super) const FOLDER_ENTRY_LIMIT: usize = 1_000_000;

fn visit_backups(
    folder: &Path,
    scan: BackupScan<'_>,
    mut visit: impl FnMut(PathBuf, Option<BackupManifest>) -> io::Result<()>,
) -> io::Result<()> {
    const GENERATION_LIMIT: usize = 4096;
    let mut generations = 0;
    let mut remaining = match scan {
        BackupScan::Browse(_) => MAX_MESSAGE_BYTES,
        BackupScan::Retention => 64 * 1024 * 1024,
    };
    for (index, entry) in fs::read_dir(folder)?.enumerate() {
        if let BackupScan::Browse(Some(stop)) = scan
            && stop.is_cancelled()
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if index >= FOLDER_ENTRY_LIMIT {
            return Err(io::Error::other("too many entries in the backup folder"));
        }
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        let selected = match scan {
            BackupScan::Retention => publication::is_backup_folder(&path)?,
            BackupScan::Browse(_) => entry_identity(&path)?.is_folder,
        };
        if !selected {
            continue;
        }
        let manifest = read_backup_manifest(&path, manifest_reader(Some(&mut remaining)));
        // Only retention considers a marked folder whose manifest was never published.
        if matches!(manifest, Ok(None)) && matches!(scan, BackupScan::Browse(_)) {
            continue;
        }
        generations += 1;
        if generations > GENERATION_LIMIT {
            return Err(io::Error::other("too many backup generations"));
        }
        match manifest {
            Ok(manifest) => visit(path, manifest)?,
            Err(BackupManifestError::Read(failure)) => return Err(failure),
            Err(
                error @ (BackupManifestError::InvalidFile(_)
                | BackupManifestError::Parse(_)
                | BackupManifestError::Check(_)),
            ) => {
                tracing::warn!(
                    backup = %entry.path().display(),
                    error = &error as &(dyn Error + 'static),
                    "the backup's manifest does not read and the backup is passed over"
                );
            }
        }
    }
    Ok(())
}

// Preserve the checked file through the rename, including its original identity.
fn check_and_place(
    active: Arc<WritingBackup>,
    home: &Path,
    staged: &Path,
    held: Arc<File>,
) -> Result<MirrorInputs, BackupRunError> {
    let folder = &active.folder;
    active.verify_stage().map_err(at(folder))?;
    let staging_name = staged
        .file_name()
        .and_then(|name| name.to_str())
        .expect("the staging name is fixed");
    let selected = file_facts_of(&held).map_err(at(staged))?;
    if published_file(folder, staging_name).map_err(at(staged))? != selected {
        return Err(at(staged)(io::Error::other("the staged copy was replaced")));
    }
    // Open for writing because the copy keeps the source's journal mode.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let connection = Connection::open_with_flags(staged, flags).map_err(BackupRunError::Check)?;
    active.verify().map_err(at(folder))?;
    if entry_identity(staged).map_err(at(staged))?.identity != selected.identity {
        return Err(at(staged)(io::Error::other(
            "the staged copy changed while opening",
        )));
    }
    let data = data_folder(home);
    let owners = verify_backup_snapshot(&connection).map_err(BackupRunError::Unusable)?;
    let database = folder.join(BACKUP_DATABASE_FILE_NAME);
    let sources =
        MirrorSources::read(&data, &database, &connection).map_err(BackupRunError::MirrorRoots)?;
    connection
        .close()
        .map_err(|(_connection, failure)| BackupRunError::Check(failure))?;
    flush_file(staged).map_err(at(staged))?;
    active.verify().map_err(at(folder))?;
    let checked = published_file(folder, staging_name).map_err(at(staged))?;
    if checked != selected {
        return Err(at(staged)(io::Error::other(
            "the staged copy changed during its check",
        )));
    }
    drop(held);
    rename_without_replacing(staged, &database).map_err(at(&database))?;
    flush_folder(folder).map_err(at(folder))?;
    let placed = published_file(folder, BACKUP_DATABASE_FILE_NAME).map_err(at(&database))?;
    if placed.identity != checked.identity || placed.size != checked.size {
        return Err(at(&database)(io::Error::other(
            "the checked database changed",
        )));
    }
    let copy = CheckedCopy::finish(active, placed, home, owners).map_err(at(&database))?;
    // Keep the first selection through reading the previous listing and
    // updating the mirror. A later preparation cannot grant a new owner.
    let mirror = prepare_mirror_folder(&copy.active.destination().join(MIRROR_FOLDER_NAME))
        .map_err(BackupRunError::MirrorRoots)?;
    Ok((copy, Arc::new(sources), Arc::new(mirror)))
}

fn read_last_run(
    connection: &Connection,
    boundary: Option<SessionEventType>,
) -> Result<Option<BackupLastRun>, BackupLastRunError> {
    let mut statement = connection.prepare_cached(&LAST_RUN_SQL)?;
    let mut rows = statement.query((
        DAEMON_SCOPE_SENTINEL_SESSION_ID.text().as_str(),
        boundary.map(SessionEventType::as_str),
    ))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let event_type: String = row.get(0)?;
    // A restore supersedes the run history copied from another store.
    if event_type == SessionEventType::DaemonBackupRestored.as_str() {
        return Ok(None);
    }
    let finished_at = text_column(row, 1, WireInstant::try_from)?;
    let event_id = text_column(row, 3, FreeFormText::new)?;
    if event_type == SessionEventType::DaemonBackupCompleted.as_str() {
        let payload: DaemonBackupCompletedPayload =
            text_column(row, 2, |text| serde_json::from_str(&text))?;
        return Ok(Some(BackupLastRun::Completed {
            event_id,
            finished_at,
            backup_id: payload.backup_id,
            total_bytes: payload.total_bytes,
            message: None,
        }));
    }
    let payload: DaemonBackupFailedPayload =
        text_column(row, 2, |text| serde_json::from_str(&text))?;
    Ok(Some(BackupLastRun::Failed {
        event_id,
        finished_at,
        message: payload.message,
        backup_id: None,
        total_bytes: None,
    }))
}

// When `last_run` ended, on the wall clock.
fn last_finished_at(last_run: &BackupLastRun) -> Option<SystemTime> {
    let (BackupLastRun::Completed { finished_at, .. } | BackupLastRun::Failed { finished_at, .. }) =
        last_run;
    finished_at.timestamp().map(SystemTime::from)
}

// The failure at `path`.
fn at(path: &Path) -> impl FnOnce(io::Error) -> BackupRunError + use<> {
    let path = path.to_path_buf();
    move |source| BackupRunError::Folder { path, source }
}

#[cfg(test)]
pub(crate) mod tests;
