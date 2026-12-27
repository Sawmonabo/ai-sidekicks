//! The service's status file as a client reads it while the service is not answering, and the
//! removal of a `stopping` record whose service has ended, which a reader would otherwise take as a
//! stop still under way.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sidekicks_contracts::daemon::data::DAEMON_LOCK_FILE_NAME;
use sidekicks_contracts::daemon::service_status::{DaemonCannotStart, ServiceStatusFile};
use sidekicks_platforms::{
    DaemonRunFolder, HeldFolder, ManualStopSource, PrivateFileLock, RunFile,
    create_private_run_folder, open_file_identity, pin_identified_process, wsl,
};
use sidekicks_std::file::bounded_read::FileSnapshot;
use tokio_util::sync::CancellationToken;

/// Room for a full repair path even if each code point needs a JSON surrogate pair,
/// plus the status fields. The other records hold only short identifiers and a timestamp.
const STATUS_BYTES: usize = 64 * 1024;

/// The run selected before an ending that may have to force the service to exit.
pub(crate) struct PendingStop {
    parent: HeldFolder,
    token: Option<File>,
    previous: Option<(ManualStopSource, String)>,
    /// Only a positive reply on the selected link acknowledges this service's stop.
    pub(crate) accepted: bool,
}

/// Why the status file did not read.
#[derive(Debug, thiserror::Error)]
pub enum ServiceStatusReadError {
    /// The file is there but could not be read.
    #[error("could not read the background service's status from {}", path.display())]
    Read {
        /// The status file.
        path: PathBuf,
        /// The system's error.
        #[source]
        source: io::Error,
    },
    /// The file's bytes hold no status, as a power loss can leave a write.
    #[error("the background service's status in {} does not read", path.display())]
    Unparsed {
        /// The status file.
        path: PathBuf,
        /// Why the bytes do not parse.
        #[source]
        source: serde_json::Error,
    },
}

impl PendingStop {
    /// Keep the selected folder and token identity without reading the credential.
    /// Fail on unsafe entries and leave an absent instance alone.
    pub(crate) fn select(run: &DaemonRunFolder) -> io::Result<Option<Self>> {
        let Some(parent) = run.hold_private_if_present().map_err(io::Error::other)? else {
            return Ok(None);
        };
        let token = Self::open_token(run, &parent)?;
        let previous = read_manual_stop(run)?;
        run.verify_parent(&parent)?;
        Ok(Some(Self {
            parent,
            token,
            previous,
            accepted: false,
        }))
    }

    /// Refuse an ending that would cross a credential rotation or a displaced folder.
    /// A handshake may have retried on a different service after the initial selection.
    pub(crate) fn require_selected(&self, run: &DaemonRunFolder) -> io::Result<()> {
        run.verify_parent(&self.parent)?;
        let current = Self::open_token(run, &self.parent)?;
        if current.as_ref().map(open_file_identity).transpose()?
            != self.token.as_ref().map(open_file_identity).transpose()?
        {
            return Err(io::Error::other(
                "The background service changed during the stop.",
            ));
        }
        Ok(())
    }

    /// Complete a missing stop. Only our own publication or the selected service's
    /// acknowledged stop belongs to this ending. Another client may already have
    /// stopped the service again while it drained without a listener.
    pub(crate) fn record(self, run: &DaemonRunFolder) -> io::Result<Option<String>> {
        self.require_selected(run)?;
        let mut observed = read_manual_stop(run)?;
        let mut published = None;
        if observed == self.previous || observed.is_none() {
            published = run.record_manual_stop_while(ManualStopSource::Client, || {
                self.require_selected(run)?;
                observed = read_manual_stop(run)?;
                Ok(observed == self.previous || observed.is_none())
            })?;
        }
        self.require_selected(run)?;
        Ok(match (published, observed) {
            (Some(nonce), _) => Some(uuid::Uuid::from_bytes(nonce).to_string()),
            (None, Some((ManualStopSource::Service, nonce))) if self.accepted => Some(nonce),
            _ => None,
        })
    }

    fn open_token(run: &DaemonRunFolder, parent: &HeldFolder) -> io::Result<Option<File>> {
        let name = Path::new(DaemonRunFolder::TOKEN_FILE_NAME);
        let Some((file, _)) = parent.open_isolated_file(&run.folder_path, name)? else {
            return Ok(None);
        };
        run.verify_file(parent, &run.folder_path.join(name), &file)?;
        Ok(Some(file))
    }
}

/// Read a private service record, returning `None` for an absent run folder or file.
/// Blocks on the filesystem. Fails as [`ServiceStatusReadError`] describes.
pub fn read_service_status(
    run: &DaemonRunFolder,
) -> Result<Option<ServiceStatusFile>, ServiceStatusReadError> {
    let opened = open_status(run).map_err(|source| ServiceStatusReadError::Read {
        path: run.status_path.clone(),
        source,
    })?;
    opened
        .map(|(_, snapshot)| parse_status(&run.status_path, &snapshot.bytes))
        .transpose()
}

/// Return the baseline for a fresh launch or an unchanged observation. A new Stop
/// returns none. Blocks and fails on an unsafe folder, unreadable file or torn data.
pub fn observe_manual_stop(
    run: &DaemonRunFolder,
    previous: Option<&str>,
) -> io::Result<Option<String>> {
    let current = read_manual_stop(run)?
        .map(|(_, nonce)| nonce)
        .unwrap_or_default();
    Ok(match previous {
        Some(known) if !current.is_empty() && current != known => None,
        Some(known) => Some(known.to_owned()),
        None => Some(current),
    })
}

fn read_manual_stop(run: &DaemonRunFolder) -> io::Result<Option<(ManualStopSource, String)>> {
    let Some(parent) = run.hold_private_if_present().map_err(io::Error::other)? else {
        return Ok(None);
    };
    let path = RunFile::ManualStop.path(run);
    let Some(snapshot) = FileSnapshot::read_isolated_checked(
        &parent,
        &path,
        DaemonRunFolder::MANUAL_STOP_BYTES,
        |file| run.verify_file(&parent, &path, file),
    )?
    else {
        run.verify_parent(&parent)?;
        return Ok(None);
    };
    let (source, nonce) = ManualStopSource::decode(&snapshot.bytes)?;
    Ok(Some((source, uuid::Uuid::from_bytes(nonce).to_string())))
}

/// Whether a service holds the data folder at `data_folder`: its lock file locked, read through a
/// shared lock tried once on the file opened read only, which neither creates nor changes it. A
/// folder with no lock file is not held. Fails, naming the file, when it cannot be opened or
/// locked.
pub fn is_data_folder_held(data_folder: &Path) -> io::Result<bool> {
    let path = data_folder.join(DAEMON_LOCK_FILE_NAME);
    let unreadable = |failure: io::Error| {
        io::Error::new(
            failure.kind(),
            format!(
                "could not read whether a background service holds {}: {failure}",
                path.display()
            ),
        )
    };
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(failure) => return Err(unreadable(failure)),
    };
    // The probe's shared lock is freed as the file closes on return.
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(failure)) => Err(unreadable(failure)),
    }
}

/// Exclude a service start while replacing a stopped service's program or registration.
/// Blocks for up to a second on contention. Refuse unsafe storage or a still-held lock.
pub fn hold_stopped_data_folder(data_folder: &Path) -> io::Result<PrivateFileLock> {
    wsl::check_native_storage(data_folder)?;
    PrivateFileLock::acquire(
        &data_folder.join(DAEMON_LOCK_FILE_NAME),
        Instant::now() + Duration::from_secs(1),
        &CancellationToken::new(),
    )
}

/// Record revoked login consent only in an empty slot. When consent returns,
/// clear only this observation, preserving any stop or startup fault that
/// arrived in the meantime. Refuse an unsafe folder or a failed publication.
pub fn record_login_consent(run: &DaemonRunFolder, denied: bool) -> io::Result<()> {
    let refusal = ServiceStatusFile::CannotStart(DaemonCannotStart::TurnedOffInLoginItems {});
    if let Some((parent, original)) = open_status(run)? {
        if !denied
            && matches!(parse_status(&run.status_path, &original.bytes), Ok(status) if status == refusal)
        {
            remove_status_snapshot(run, &parent, &original)?;
        }
        return Ok(());
    }
    if denied {
        if run
            .hold_private_if_present()
            .map_err(io::Error::other)?
            .is_none()
        {
            create_private_run_folder(&run.folder_path)?;
        }
        let contents = serde_json::to_vec(&refusal)?;
        if let Some(publication) = RunFile::Status
            .replace_while(run, &contents, || Ok(open_status(run)?.is_none()))
            .map_err(io::Error::other)?
        {
            drop(publication.finish(run)?);
        }
    }
    Ok(())
}

/// Remove only a stale `stopping` record. Leave torn data, a live stop or a new record
/// alone. Blocks on the filesystem and process lookup. Fails on unsafe files, an
/// unreadable process or an unsuccessful removal.
pub(crate) fn remove_stale_stopping(run: &DaemonRunFolder) -> io::Result<()> {
    let Some((parent, original)) = open_status(run)? else {
        return Ok(());
    };
    let Ok(ServiceStatusFile::Stopping(stopping)) = parse_status(&run.status_path, &original.bytes)
    else {
        return Ok(());
    };
    if pin_identified_process(&stopping.process)?.is_some() {
        return Ok(());
    }
    remove_status_snapshot(run, &parent, &original)
}

fn remove_status_snapshot(
    run: &DaemonRunFolder,
    parent: &HeldFolder,
    original: &FileSnapshot,
) -> io::Result<()> {
    // The status check can outlast this record. Recheck the name and grants
    // before starting removal, then compare the contents inside the native operation.
    let removed = run
        .verify_file(parent, &run.status_path, original.file())
        .and_then(|()| {
            parent.remove_regular_file_while(
                &run.folder_path,
                Path::new(DaemonRunFolder::STATUS_FILE_NAME),
                original.file(),
                || match read_snapshot(run, parent)? {
                    Some(current) => original.still_matches(&current),
                    None => Ok(false),
                },
            )
        });
    let Err(error) = removed else {
        return Ok(());
    };
    // A replaced file can lose its last link, fail a name check or disappear
    // before removal. Only accept a missing or different private child under
    // the same parent. Never retry removal against the replacement.
    if matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData
    ) {
        let Some(current) = read_snapshot(run, parent)? else {
            return Ok(());
        };
        if open_file_identity(original.file())? != open_file_identity(current.file())? {
            return Ok(());
        }
    }
    Err(error)
}

fn open_status(run: &DaemonRunFolder) -> io::Result<Option<(HeldFolder, FileSnapshot)>> {
    let Some(parent) = run.hold_private_if_present().map_err(io::Error::other)? else {
        return Ok(None);
    };
    if run.status_path != run.folder_path.join(DaemonRunFolder::STATUS_FILE_NAME) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(read_snapshot(run, &parent)?.map(|snapshot| (parent, snapshot)))
}

fn read_snapshot(run: &DaemonRunFolder, parent: &HeldFolder) -> io::Result<Option<FileSnapshot>> {
    let snapshot =
        FileSnapshot::read_isolated_checked(parent, &run.status_path, STATUS_BYTES, |file| {
            run.verify_file(parent, &run.status_path, file)
        })?;
    if snapshot.is_none() {
        run.verify_parent(parent)?;
    }
    Ok(snapshot)
}

fn parse_status(path: &Path, bytes: &[u8]) -> Result<ServiceStatusFile, ServiceStatusReadError> {
    serde_json::from_slice(bytes).map_err(|source| ServiceStatusReadError::Unparsed {
        path: path.to_path_buf(),
        source,
    })
}
