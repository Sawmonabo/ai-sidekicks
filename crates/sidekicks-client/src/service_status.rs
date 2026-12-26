//! The service's status file as a client reads it while the service is not answering, and the
//! removal of a `stopping` record whose service has ended, which a reader would otherwise take as a
//! stop still under way.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::daemon::service_status::ServiceStatusFile;
use sidekicks_platforms::{
    DaemonRunFolder, HeldFolder, open_file_identity, pin_identified_process,
};
use sidekicks_std::file::bounded_read::FileSnapshot;

/// Room for a full repair path even if each code point needs a JSON surrogate pair,
/// plus the status fields. The other records hold only short identifiers and a timestamp.
const STATUS_BYTES: usize = 64 * 1024;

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
    // The process lookup can outlast this record. Recheck the name and grants
    // before starting removal, then compare the contents inside the native operation.
    let removed = run
        .verify_file(&parent, &run.status_path, original.file())
        .and_then(|()| {
            parent.remove_regular_file_while(
                &run.folder_path,
                Path::new(DaemonRunFolder::STATUS_FILE_NAME),
                original.file(),
                || match read_snapshot(run, &parent)? {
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
        let Some(current) = read_snapshot(run, &parent)? else {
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
