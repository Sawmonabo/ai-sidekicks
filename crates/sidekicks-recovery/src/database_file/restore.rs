//! The `database restore` mode: the service's store and the person's kept files put back from one
//! backup, run with the service stopped, since it replaces the file the service holds. It makes
//! the data folder when it is missing and takes its lock, so it is refused while a service runs;
//! checks the backup with SQLite and records the restore event in a staging copy. It then writes
//! the stop intent in staging and exchanges the files under a durable restore journal. If
//! publication is interrupted, the next start resolves it before opening SQLite. The mode
//! answers with one JSON object on standard output.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use sidekicks_contracts::daemon::backup::{
    BACKUP_DATABASE_FILE_NAME, BACKUP_MANIFEST_FILE_NAME, BackupId, BackupManifest,
    BackupManifestError, DaemonBackupRestoredPayload, read_backup_manifest,
};
use sidekicks_contracts::daemon::data::{DAEMON_LOCK_FILE_NAME, DAEMON_PROCESS_ID_FILE_NAME};
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::event::envelope::{DAEMON_SCOPE_SENTINEL_SESSION_ID, EventOccurredAt};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_platforms::{
    HeldFolder, PathRules, create_missing_private_folders, entry_identity, real_path,
};
use sidekicks_provider::runtime_binding::store::metadata::discard_restored_routes;
use sidekicks_session::checkpoints::shadows::large_folder;
use sidekicks_session::checkpoints::volume_folders::RESTORED_CLONES_SEGMENT;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use sidekicks_std::file::manifest::manifest_reader;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::file::time_precision::probe_time_precision;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::standard_error::write_error_line;
use sidekicks_std::standard_output::write_json_line;
use sidekicks_store::backup_mirror::{
    MIRROR_FOLDER_NAME, MIRROR_ROOTS_FILE_NAME, MirrorCopySource, MirrorDirectory, MirrorError,
    MirrorRoot, bring_level,
};
use sidekicks_store::data_folder::lock::{DataFolderLock, DataFolderLockError, HeldDataFolder};
use sidekicks_store::data_folder::{data_folder, session_storage_root};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, SEARCH_INDEX_FOLDER_NAME, open_database,
};
use sidekicks_store::database::schema::DatabaseSchema;
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use sidekicks_store::events::log_service::{
    EventLogAppendOptions, EventLogService, EventLogServiceDependencies,
};
use sidekicks_store::events::session::appender::{SessionEventDraft, UnsequencedEventEnvelope};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use crate::database_file::check::SOUND_ROW;
use crate::database_file::newest_backup::standalone_database;
use crate::database_file::repair::{DatabaseFileRepairError, mark_staged_database_ready};
use crate::stop_intent::{StopIntentError, StopIntentFile};

mod accounts;
mod selection;
mod transaction;
pub use accounts::RestoreAccount;
pub use selection::{LiveDatabase, check_restore_destination};
use transaction::{Journal, check_mounts, mark_staging_folder, native_copy, publish};
pub use transaction::{
    RestoreChange, RestoreFiles, RestoreReplacement, check_restore_path, check_restore_settled,
    restore_staging_folder, settle_restore,
};

// The candidate has its own SQLite sidecars during preflight.
const STAGED_DATABASE_FILE_NAME: &str = "staged.db";

// Only one restore holds the data-folder lock, so a retry reclaims its predecessor's staging area.
const RESTORING_SUFFIX: &str = ".restoring";

// The restore appends one event, unprepared.
const RESTORE_STATEMENT_CAPACITY: usize = 0;

/// Why a restore failed, by its step.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RestoreError {
    /// The home folder is unknown, so the data folder is.
    #[error("the home folder is unknown, so the service's data folder is too")]
    NoHome,
    /// The data folder could not be made.
    #[error("the service's data folder could not be made at {}", path.display())]
    DataFolder {
        /// The data folder.
        path: PathBuf,
        /// The system's failure.
        #[source]
        source: io::Error,
    },
    /// The data folder is held, by a running service among others.
    #[error(transparent)]
    Held(HeldDataFolder),
    /// The data folder's lock file could not be locked, or the process id not recorded beside it.
    #[error("the service's data folder could not be taken")]
    Lock(#[source] DataFolderLockError),
    /// The backup's manifest is missing or does not read.
    #[error("{} holds no backup whose manifest reads", backup.display())]
    Manifest {
        /// The backup's folder.
        backup: PathBuf,
        /// The read's failure; none when there is no manifest.
        #[source]
        source: Option<BackupManifestError>,
    },
    /// The backup's database copy could not be staged or did not pass SQLite's checks.
    #[error("the backup's database copy {} could not be restored", path.display())]
    BackupDatabase {
        /// The copy.
        path: PathBuf,
        /// The staging or validation failure.
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// The stop intent could not be written, so the restored store's runs could not be ended as a
    /// Stop ends them; nothing was replaced.
    #[error("the stop intent could not be written before the store was replaced")]
    StopIntent(#[source] StopIntentError),
    /// A destination for the database or its companion files cannot be replaced.
    #[error("the restored database cannot replace {}", path.display())]
    Destination {
        /// The unusable destination.
        path: PathBuf,
        /// Why the destination cannot be used.
        #[source]
        source: io::Error,
    },
    /// The restored database could not be marked ready for publication.
    #[error("the restored database could not be marked ready to replace the current store")]
    Ready(#[source] DatabaseFileRepairError),
    /// The service cannot start until every destination reflects the same generation.
    #[error("the interrupted restore could not be resolved")]
    Pending(#[source] io::Error),
    /// The mirror's list did not read, or names a place outside the home folder.
    #[error("the backup's list of kept files is unusable")]
    MirrorList(#[source] io::Error),
    /// A kept place could not be put back.
    #[error("{} could not be put back from the backup", place.display())]
    Place {
        /// The place.
        place: PathBuf,
        /// The failure.
        #[source]
        source: MirrorError,
    },
    /// Stored locations or a distribution's files could not be put back.
    #[error("the backup's files or locations could not be restored")]
    Locations(#[source] io::Error),
    /// The restored store did not open.
    #[error("the restored store did not open")]
    Open(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The restore's record did not append.
    #[error("the restore could not be recorded in the restored store")]
    Record(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The restored store's writer did not close cleanly after the record.
    #[error("the restored store did not close cleanly")]
    Close(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The mode's runtime did not start.
    #[error("the restore's runtime did not start")]
    Runtime(#[source] io::Error),
    /// A blocking step of the restore ended before it finished, so what it reached is unknown.
    #[error("the restore's {step} ended before it finished")]
    Interrupted {
        /// The step, as a person reads it.
        step: &'static str,
        /// Why the step's task ended.
        #[source]
        source: JoinError,
    },
}

/// A checked native restore destination and the copy to publish there.
pub struct KeptPlace {
    /// The mirror's copy, or a relocated copy in the private staging directory.
    pub copy: PathBuf,
    /// The destination under the home folder.
    pub place: PathBuf,
    // Derived only from a permitted destination, never from the mirror's list alone.
    origin: MirrorCopySource,
}

struct CheckedBackup {
    manifest: BackupManifest,
    kept: Vec<KeptPlace>,
    staging: PathBuf,
    plans: BTreeMap<PathBuf, selection::Plan>,
}

/// Inputs to the daemon's restore of guest files and location records in the private copy.
pub struct RestoreLocations<'a> {
    /// The destination's only SQLite reader, closed before publication.
    pub live: LiveDatabase,
    /// The staged database, before publication.
    pub staged: &'a Path,
    /// The checked native roots, for staging changes such as a new home in settings.
    pub kept: &'a mut [KeptPlace],
    /// Verified account destinations for publication and rollback under the data lock.
    pub accounts: &'a mut Vec<RestoreAccount>,
    /// The selected generation.
    pub backup: &'a Path,
    /// The destination account's home folder.
    pub home: &'a Path,
    /// The selected generation's verified manifest.
    pub manifest: &'a BackupManifest,
    /// Whether the destination is an isolated instance.
    pub is_isolated: bool,
}

/// Runs `database restore` on the account's home or the given test home.
/// Writes the outcome as JSON and exits unsuccessfully when restore or outcome write fails.
pub fn run_database_restore(
    arguments: &[OsString],
    schema: &DatabaseSchema,
    isolated_home: Option<&Path>,
    restore_locations: impl RestoreFiles,
    expected_id: Option<&BackupId>,
) -> ExitCode {
    let outcome = match arguments {
        [backup_folder] => match restore_from_home(
            Path::new(backup_folder),
            schema,
            isolated_home,
            restore_locations,
            expected_id,
        ) {
            Ok(payload) => DaemonModeOutcome::Result(payload),
            Err(RestoreError::Held(held)) => held.mode_refusal(),
            Err(missing @ RestoreError::Manifest { .. }) => DaemonModeOutcome::refused(
                RefusalCode::DaemonBackupNotFound,
                describe_error(&missing),
                BTreeMap::new(),
            ),
            Err(failure) => DaemonModeOutcome::failed(format!(
                "the restore failed: {}",
                describe_error(&failure)
            )),
        },
        _ => {
            DaemonModeOutcome::failed("the restore is started with the backup's folder".to_owned())
        }
    };
    let exit_code = match outcome {
        DaemonModeOutcome::Result(_) => ExitCode::SUCCESS,
        DaemonModeOutcome::Error(_) => ExitCode::FAILURE,
    };
    if let Err(failure) = write_json_line(&outcome) {
        write_error_line(&format!(
            "the restore's outcome could not be written: {}",
            describe_error(&failure)
        ));
        return ExitCode::FAILURE;
    }
    exit_code
}

/// Restores `backup_folder` into the daemon's data folder for `home` under its exclusive lock.
/// Refuses an unusable backup before replacing live data and resolves any interrupted exchange
/// before beginning a new restore.
pub(crate) async fn restore_backup(
    home: &Path,
    backup_folder: &Path,
    schema: &DatabaseSchema,
    is_isolated: bool,
    restore_locations: impl RestoreFiles,
    expected_id: Option<&BackupId>,
) -> Result<DaemonBackupRestoredPayload, RestoreError> {
    let data_folder = data_folder(home);
    let locked_folder = data_folder.clone();
    let _lock = tokio::task::spawn_blocking(move || {
        let folder_error = |source| RestoreError::DataFolder {
            path: locked_folder.clone(),
            source,
        };
        sidekicks_platforms::wsl::check_native_storage(&locked_folder).map_err(folder_error)?;
        for name in [DAEMON_LOCK_FILE_NAME, DAEMON_PROCESS_ID_FILE_NAME] {
            check_restore_path(&locked_folder, &locked_folder.join(name))
                .map_err(RestoreError::MirrorList)?;
        }
        create_missing_private_folders(&locked_folder).map_err(folder_error)?;
        DataFolderLock::take(&locked_folder).map_err(|failure| match failure {
            DataFolderLockError::Held(held) => RestoreError::Held(held),
            DataFolderLockError::Lock { .. } | DataFolderLockError::RecordProcessId { .. } => {
                RestoreError::Lock(failure)
            }
        })
    })
    .await
    .map_err(interrupted("taking of the data folder"))??;
    let mut files = restore_locations;
    let result = async {
        settle_restore(&mut files, home, is_isolated)
            .await
            .map_err(RestoreError::Pending)?;
        let mut restored = restore_locked(
            home,
            backup_folder,
            schema,
            is_isolated,
            &mut files,
            expected_id,
        )
        .await;
        let commit = restored.as_mut().ok().map(|(_, commit)| commit);
        let settled = transaction::settle(&mut files, home, is_isolated, commit).await;
        match (restored, settled) {
            (result, Ok(())) => result.map(|(receipt, _)| receipt),
            (Ok((receipt, commit)), Err(error)) if commit.durable => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "restore committed and its cleanup must resume at startup"
                );
                Ok(receipt)
            }
            (Ok(_), Err(error)) => Err(RestoreError::Pending(error)),
            (Err(error), Err(rollback)) => {
                tracing::error!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "restore failed before its journal could be settled"
                );
                Err(RestoreError::Pending(rollback))
            }
        }
    }
    .await;
    let stopped = files.stop().await;
    match (result, stopped) {
        (result, Ok(())) => result,
        (Ok(receipt), Err(error)) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "restore committed but distribution shutdown failed"
            );
            Ok(receipt)
        }
        (Err(error), Err(stop)) => Err(RestoreError::Locations(io::Error::other(format!(
            "{}; distribution shutdown failed: {stop}",
            describe_error(&error)
        )))),
    }
}

async fn restore_locked<F: RestoreFiles>(
    home: &Path,
    backup_folder: &Path,
    schema: &DatabaseSchema,
    is_isolated: bool,
    files: &mut F,
    expected_id: Option<&BackupId>,
) -> Result<(DaemonBackupRestoredPayload, transaction::Commit), RestoreError> {
    let data_folder = data_folder(home);
    let checked_backup = backup_folder.to_path_buf();
    let checked_home = home.to_path_buf();
    let staging_parent = data_folder.clone();
    let CheckedBackup {
        manifest,
        kept,
        staging,
        plans,
    } = tokio::task::spawn_blocking(move || {
        check_backup::<F>(&checked_backup, &checked_home, &staging_parent)
    })
    .await
    .map_err(interrupted("check of the backup"))??;
    let staged = staging.join(STAGED_DATABASE_FILE_NAME);
    if expected_id.is_some_and(|expected| expected != &manifest.backup_id) {
        return Err(RestoreError::Manifest {
            backup: backup_folder.to_path_buf(),
            source: None,
        });
    }
    let store = data_folder.join(DAEMON_DATABASE_FILE_NAME);
    let (live, plans) = check_destination(&store, plans).await?;
    let mut kept = check_kept_places(
        kept,
        &data_folder,
        backup_folder,
        is_isolated.then_some(home),
    )
    .await?;
    let native = kept
        .iter()
        .map(|entry| {
            let name = entry
                .copy
                .file_name()
                .and_then(|part| part.to_str())
                .expect("each copy has its mirror root's text name");
            MirrorRoot::under_home(name.to_owned(), home, &entry.place)
                .map_err(|error| RestoreError::MirrorList(io::Error::other(error)))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut journal = Journal {
        native,
        accounts: Vec::new(),
        guests: Vec::new(),
    };
    let parts = files
        .prepare(
            RestoreLocations {
                live,
                staged: &staged,
                kept: &mut kept,
                accounts: &mut journal.accounts,
                backup: backup_folder,
                home,
                manifest: &manifest,
                is_isolated,
            },
            &mut journal.guests,
        )
        .await
        .map_err(RestoreError::Locations)?;
    let payload = DaemonBackupRestoredPayload {
        backup_id: manifest.backup_id,
        kept_distribution_parts: UniqueList::new(parts),
    };
    let folder = staging.clone();
    let destinations = accounts::Destination::select::<F>(&data_folder, &journal.accounts)
        .map_err(RestoreError::MirrorList)?;
    let native = std::mem::take(&mut journal.native);
    let (roots, copies) = tokio::task::spawn_blocking(move || {
        let mut copies = Vec::new();
        let mut roots = Vec::new();
        for destination in destinations.values() {
            destination.preflight().map_err(RestoreError::MirrorList)?;
        }
        for (entry, root) in kept.into_iter().zip(native) {
            let place = &entry.place;
            match accounts::Destination::for_mirror(&data_folder, &destinations, place)
                .map_err(RestoreError::MirrorList)?
            {
                accounts::MirrorDestination::Other => {}
                accounts::MirrorDestination::Account(owner) => {
                    owner.preflight().map_err(RestoreError::MirrorList)?;
                }
                accounts::MirrorDestination::Unrelated => continue,
            }
            let directory = entry_identity(&entry.copy)
                .map_err(RestoreError::MirrorList)?
                .is_folder;
            check_restore_destination(&data_folder, place, directory).map_err(|source| {
                RestoreError::Destination {
                    path: place.clone(),
                    source,
                }
            })?;
            copies.push(entry);
            roots.push(root);
        }
        Ok::<_, RestoreError>((roots, copies))
    })
    .await
    .map_err(interrupted("selecting the kept files"))??;

    journal.native = roots;
    transaction::stage(files, home, &staged, &mut journal, plans)
        .await
        .map_err(RestoreError::Locations)?;
    tokio::task::spawn_blocking(move || stage_mirror(&copies, &folder))
        .await
        .map_err(interrupted("staging the kept files"))??;
    let record = SessionEvent::DaemonBackupRestored(payload.clone());
    record_restore(&staged, schema, record)
        .await
        .map_err(|source| RestoreError::BackupDatabase {
            path: backup_folder.join(BACKUP_DATABASE_FILE_NAME),
            source: Box::new(source),
        })?;
    let candidate = staging.join(DAEMON_DATABASE_FILE_NAME);
    StopIntentFile::new(&candidate)
        .write_whole()
        .await
        .map_err(RestoreError::StopIntent)?;
    mark_staged_database_ready(staged, &candidate)
        .await
        .map_err(RestoreError::Ready)?;
    let commit = publish(files, home, is_isolated, journal)
        .await
        .map_err(RestoreError::Locations)?;
    Ok((payload, commit))
}

fn restore_from_home(
    backup_folder: &Path,
    schema: &DatabaseSchema,
    isolated_home: Option<&Path>,
    restore_locations: impl RestoreFiles,
    expected_id: Option<&BackupId>,
) -> Result<DaemonBackupRestoredPayload, RestoreError> {
    let home = isolated_home
        .map(Path::to_path_buf)
        .or_else(std::env::home_dir)
        .ok_or(RestoreError::NoHome)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(RestoreError::Runtime)?
        .block_on(restore_backup(
            &home,
            backup_folder,
            schema,
            isolated_home.is_some(),
            restore_locations,
            expected_id,
        ))
}

// The failure of the blocking `step` whose task ended before it finished.
fn interrupted(step: &'static str) -> impl FnOnce(JoinError) -> RestoreError {
    move |source| RestoreError::Interrupted { step, source }
}

// Reads the mirror list and verifies the staged copy that will replace the store.
fn check_backup<F: RestoreFiles>(
    backup_folder: &Path,
    home: &Path,
    data_folder: &Path,
) -> Result<CheckedBackup, RestoreError> {
    let missing_manifest = |source| RestoreError::Manifest {
        backup: backup_folder.to_path_buf(),
        source,
    };
    check_restore_path(
        backup_folder,
        &backup_folder.join(BACKUP_MANIFEST_FILE_NAME),
    )
    .map_err(|error| missing_manifest(Some(BackupManifestError::Read(error))))?;
    let manifest = read_backup_manifest(backup_folder, manifest_reader(None))
        .map_err(|failure| missing_manifest(Some(failure)))?
        .ok_or_else(|| missing_manifest(None))?;
    let mut kept = match backup_folder.parent() {
        Some(backups_folder) => {
            read_kept_places::<F>(&backups_folder.join(MIRROR_FOLDER_NAME), home)?
        }
        None => Vec::new(),
    };
    let mut plans =
        selection::native_plans(data_folder, kept.iter().map(|item| item.place.as_path()))?;
    let backup_database = backup_folder.join(BACKUP_DATABASE_FILE_NAME);
    let staging = stage_database::<F>(&backup_database, data_folder, &mut kept, &mut plans)
        .map_err(|source| RestoreError::BackupDatabase {
            path: backup_database,
            source,
        })?;
    Ok(CheckedBackup {
        manifest,
        kept,
        staging,
        plans,
    })
}

fn stage_database<F: RestoreFiles>(
    backup: &Path,
    data_folder: &Path,
    kept: &mut Vec<KeptPlace>,
    plans: &mut BTreeMap<PathBuf, selection::Plan>,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    let from = CopyRoot::parent_of(backup)?;
    let database = from.source(backup)?;
    if !standalone_database(backup)? {
        return Err("the backup must be a regular database copy without an active journal".into());
    }
    let staging_path = restore_staging_folder(data_folder);
    let staging_name = staging_path
        .file_name()
        .expect("the staging folder has a name");
    if paths_overlap(
        &real_path(data_folder)?.join(staging_name),
        &real_path(backup)?,
    ) {
        return Err("the backup is inside the restore's staging folder".into());
    }
    let data = HeldFolder::open_stored(data_folder, data_folder)?;
    check_restore_path(data_folder, &staging_path)?;
    // A crash before the first write or after the final unlink leaves only the empty directory.
    if let Some(empty) = HeldFolder::open_stored(data_folder, &staging_path).none_if_missing()? {
        empty.remove_empty(&staging_path)?;
    }
    let held = data.create_held_private_child(data_folder, staging_name)?;
    mark_staging_folder(&staging_path, &held)?;
    let staging = staging_path;
    let to = CopyRoot::from_held(&staging, held)?;
    let staged = staging.join(STAGED_DATABASE_FILE_NAME);
    // Make the copy writable before publication, even for a read-only archive.
    let copied = database.clone_or_copy(&to, &staged, CopyPolicy::Private, || {
        data.require_named_entry(data_folder)?;
        if !standalone_database(backup)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })?;
    copied.into_readable_facts(&to)?;
    // The only staging sidecars SQLite may create are private to this restore.
    let connection = open_database_reader(&staged, RESTORE_STATEMENT_CAPACITY)?;
    let _state = read_session_state(&connection, &DAEMON_SCOPE_SENTINEL_SESSION_ID)?;
    let integrity: String =
        connection.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    if integrity != SOUND_ROW {
        return Err(format!("SQLite integrity check failed: {integrity}").into());
    }
    let foreign_keys_invalid: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |row| row.get(0),
    )?;
    if foreign_keys_invalid {
        return Err("SQLite foreign key check failed".into());
    }
    selection::workflow_plans::<F>(data_folder, &connection, kept, plans)?;
    connection.close().map_err(|(_, failure)| failure)?;
    Ok(staging)
}

async fn check_destination(
    store: &Path,
    mut plans: BTreeMap<PathBuf, selection::Plan>,
) -> Result<(LiveDatabase, BTreeMap<PathBuf, selection::Plan>), RestoreError> {
    let store = store.to_owned();
    tokio::task::spawn_blocking(move || {
        let data = super::store_folder(&store);
        for path in super::database_files(&store) {
            check_restore_destination(data, &path, false)
                .map_err(|source| RestoreError::Destination { path, source })?;
        }
        let live = LiveDatabase::open(data, &mut plans).map_err(RestoreError::Locations)?;
        Ok((live, plans))
    })
    .await
    .map_err(interrupted("checking the database destination"))?
}

// Reads the mirror's list and answers each place whose copy the mirror holds under `home`.
fn read_kept_places<F: RestoreFiles>(
    mirror_folder: &Path,
    home: &Path,
) -> Result<Vec<KeptPlace>, RestoreError> {
    check_restore_path(mirror_folder, &mirror_folder.join(MIRROR_ROOTS_FILE_NAME))
        .map_err(RestoreError::MirrorList)?;
    let Some(list) = fs::read(mirror_folder.join(MIRROR_ROOTS_FILE_NAME))
        .none_if_missing()
        .map_err(RestoreError::MirrorList)?
    else {
        return Ok(Vec::new());
    };
    let roots: Vec<MirrorRoot> = serde_json::from_slice(&list)
        .map_err(|failure| RestoreError::MirrorList(failure.into()))?;
    let mut kept = Vec::new();
    let data = data_folder(home);
    for root in roots {
        if !F::permits(home, &root) {
            return Err(RestoreError::MirrorList(io::Error::other(format!(
                "{} is not a managed backup location",
                root.name()
            ))));
        }
        let copy = mirror_folder.join(root.name());
        check_restore_path(mirror_folder, &copy).map_err(RestoreError::MirrorList)?;
        if fs::symlink_metadata(&copy)
            .none_if_missing()
            .map_err(RestoreError::MirrorList)?
            .is_none()
        {
            continue;
        }
        let place = root.place(home);
        let origin = if place == session_storage_root(&data) {
            MirrorCopySource::Sessions(large_folder(Path::new("")))
        } else if place.starts_with(data.join(RESTORED_CLONES_SEGMENT)) {
            let selected = HeldFolder::open_stored(mirror_folder, &copy)
                .and_then(|held| MirrorDirectory::clones(mirror_folder, &copy, &held))
                .map_err(RestoreError::MirrorList)?;
            MirrorCopySource::Selected(selected)
        } else {
            MirrorCopySource::Place
        };
        kept.push(KeptPlace {
            copy,
            place,
            origin,
        });
    }
    Ok(kept)
}

async fn check_kept_places(
    kept: Vec<KeptPlace>,
    data_folder: &Path,
    backup_folder: &Path,
    isolated_home: Option<&Path>,
) -> Result<Vec<KeptPlace>, RestoreError> {
    let backup = resolve_real_location(backup_folder)
        .await
        .map_err(RestoreError::MirrorList)?;
    let data = resolve_real_location(data_folder)
        .await
        .map_err(RestoreError::MirrorList)?;
    let index = data_folder.join(SEARCH_INDEX_FOLDER_NAME);
    check_restore_path(data_folder, &index).map_err(RestoreError::MirrorList)?;
    if paths_overlap(&backup, &data.join(SEARCH_INDEX_FOLDER_NAME)) {
        return Err(RestoreError::MirrorList(io::Error::other(
            "the selected backup overlaps the search index",
        )));
    }
    tokio::task::spawn_blocking(move || {
        let data = index.parent().expect("the index is inside the data folder");
        check_restore_destination(data, &index, true)
    })
    .await
    .map_err(interrupted("checking the search index"))?
    .map_err(RestoreError::MirrorList)?;
    let Some(first) = kept.first() else {
        return Ok(kept);
    };
    let mirror_folder = first
        .copy
        .parent()
        .expect("every copy is in the mirror folder");
    let mirror = resolve_real_location(mirror_folder)
        .await
        .map_err(RestoreError::MirrorList)?;
    if paths_overlap(&mirror, &data.join(SEARCH_INDEX_FOLDER_NAME)) {
        return Err(RestoreError::MirrorList(io::Error::other(
            "the backup mirror overlaps the search index",
        )));
    }
    let mut paths: Vec<_> = kept
        .iter()
        .map(|entry| PathRules::NATIVE.comparable_components(&entry.place))
        .collect();
    paths.sort_unstable();
    if paths.windows(2).any(|pair| pair[1].starts_with(&pair[0])) {
        return Err(RestoreError::MirrorList(io::Error::other(
            "two backup roots overlap",
        )));
    }
    for KeptPlace { place, .. } in &kept {
        let resolved = resolve_real_location(place)
            .await
            .map_err(RestoreError::MirrorList)?;
        if let Some(home) = isolated_home
            && !PathRules::NATIVE.is_within(home, &resolved)
        {
            return Err(RestoreError::MirrorList(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is outside the isolated home", place.display()),
            )));
        }
        check_restore_path(data_folder, place).map_err(RestoreError::MirrorList)?;
        if is_protected_store_place(data_folder, place)
            || is_protected_store_place(&data, &resolved)
            || paths_overlap(&backup, &resolved)
            || paths_overlap(&mirror, &resolved)
        {
            return Err(RestoreError::MirrorList(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} overlaps the service's store or the backup",
                    place.display()
                ),
            )));
        }
    }
    tokio::task::spawn_blocking(move || {
        for KeptPlace { place, .. } in &kept {
            check_mounts(place).map_err(RestoreError::MirrorList)?;
        }
        Ok(kept)
    })
    .await
    .map_err(interrupted("check of the kept places"))?
}

fn paths_overlap(first: &Path, second: &Path) -> bool {
    let first = PathRules::NATIVE.comparable_components(first);
    let second = PathRules::NATIVE.comparable_components(second);
    first.starts_with(&second) || second.starts_with(&first)
}

fn is_protected_store_place(data_folder: &Path, place: &Path) -> bool {
    let rules = PathRules::NATIVE;
    let data = rules.comparable_components(data_folder);
    let place = rules.comparable_components(place);
    if data.starts_with(&place) {
        return true;
    }
    let Some(name) = place
        .strip_prefix(data.as_slice())
        .and_then(|tail| tail.first())
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    let database = rules.environment_name_key(DAEMON_DATABASE_FILE_NAME);
    name == rules.environment_name_key(DAEMON_LOCK_FILE_NAME)
        || name == rules.environment_name_key(DAEMON_PROCESS_ID_FILE_NAME)
        || name
            .strip_prefix(database.as_ref())
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['-', '.']))
}

// A read error or a full disk cannot touch the live tree. An empty slot forces a complete copy.
fn stage_mirror(kept: &[KeptPlace], folder: &Path) -> Result<(), RestoreError> {
    let stop = CancellationToken::new();
    let precision = probe_time_precision(folder).map_err(RestoreError::MirrorList)?;
    for (
        index,
        KeptPlace {
            copy,
            place,
            origin,
        },
    ) in kept.iter().enumerate()
    {
        let staged = native_copy(folder, index);
        bring_level(copy, origin, &staged, precision, &stop).map_err(|source| {
            RestoreError::Place {
                place: place.clone(),
                source,
            }
        })?;
        if !staged.try_exists().map_err(RestoreError::MirrorList)? {
            return Err(RestoreError::MirrorList(io::Error::other(
                "a mirror copy disappeared",
            )));
        }
    }
    Ok(())
}

// Appends `event` on the service's own session of the store at `store`, opened with `schema`,
// through the one writer, and closes it.
async fn record_restore(
    store: &Path,
    schema: &DatabaseSchema,
    event: SessionEvent,
) -> Result<(), RestoreError> {
    let opened = store.to_path_buf();
    let opened_schema = schema.clone();
    let writer = Arc::new(
        DatabaseWriter::open(
            move || open_database(&opened, &opened_schema),
            DatabaseWriterOptions::default(),
        )
        .await
        .map_err(|failure| RestoreError::Open(Box::new(failure)))?,
    );
    let event_log = EventLogService::new(EventLogServiceDependencies {
        writer: Arc::clone(&writer),
        pool: Arc::new(DatabaseReadPool::new(
            store.to_path_buf(),
            RESTORE_STATEMENT_CAPACITY,
        )),
        followers: Arc::new(SessionEventFollowers::default()),
        projection_statements: None,
        refuse_session_write: None,
        read_damaged_from_sequence: None,
    });
    let draft = SessionEventDraft::of_session(*DAEMON_SCOPE_SENTINEL_SESSION_ID, &event)
        .map_err(|failure| RestoreError::Record(Box::new(failure)))?;
    let envelope = UnsequencedEventEnvelope::new(
        draft,
        EventOccurredAt::now(),
        None,
        None,
        SESSION_EVENT_VERSION.clone(),
    );
    let options = EventLogAppendOptions {
        transactional_prelude: vec![discard_restored_routes()],
        ..EventLogAppendOptions::default()
    };
    let appended = event_log.append(envelope, options).await;
    let closed = writer.close(None).await;
    appended.map_err(|failure| RestoreError::Record(Box::new(failure)))?;
    closed.map_err(|failure| RestoreError::Close(Box::new(failure)))?;
    Ok(())
}

#[cfg(test)]
mod tests;
