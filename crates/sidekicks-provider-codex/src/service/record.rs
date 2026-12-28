//! Where a daemon keeps the record of each lasting Codex service on a Codex folder, the person's
//! own or an account's home, so a later daemon finds the same processes again: one JSON file per
//! service, named for the socket it listens on, holding its process, the home's own socket, where
//! its socket really is, whether it was asked to drain, whether a service started beside it took
//! its place and the token, tag and port it exports its telemetry under, readable by the user
//! alone, in a folder per Codex folder under the daemon's data folder, never in the Codex folder
//! itself; each is replaced whole through a temporary file and read or written only under the one
//! lock of its Codex folder's records, so two daemons never start two services on one socket. The
//! lock's file is never removed: a lock follows the open file, so removing a file someone waits on
//! would hand the next taker a lock on another file. A record that does not read, damaged, cut
//! short or of another shape, is told apart by its error, which names where and how the read
//! failed and never the text, since it holds a live token; what can still be read of it is the
//! process, sockets and whether a shutdown might have been requested.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::error::Category;
use sidekicks_platforms::{
    LeftoverSweep, PrivateFileLock, ProcessRecord, real_path, replace_file_atomically,
};
use sidekicks_provider::service_log::{is_provider_home_key, provider_home_key};
use sidekicks_std::missing_entry::MissingEntry as _;
use tokio_util::sync::CancellationToken;

use crate::lifecycle::CODEX_SERVICE_STARTUP_TIMEOUT;
use crate::privacy::LaunchRestrictions;

/// The folder in the data folder that holds the lasting services' records.
pub(crate) const RECORD_FOLDER_NAME: &str = "codex-services";

/// The end of a record file's name, after the socket's own name.
const RECORD_FILE_SUFFIX: &str = ".json";

/// The file whose lock guards every record of one Codex folder, beside them.
const RECORDS_LOCK_NAME: &str = "records.lock";

/// The mode a record is written with, before the umask: the user's alone.
const RECORD_FILE_MODE: u32 = 0o600;

/// What a record keeps of one lasting service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LastingServiceRecord {
    /// What a later daemon re-pins the service's process from.
    pub(crate) process: ProcessRecord,
    /// The home's own control socket, a link to the service's socket where it listens on one of
    /// its own, which an end of the service takes off it.
    pub(crate) home_socket: PathBuf,
    /// Key of the personal folder selected for this process. An unknown folder cannot
    /// authorize reuse of an account's launch switches.
    pub(crate) personal_home_key: Option<String>,
    /// Negative switches applied before initialization. Rejoining cannot change them.
    pub(crate) restrictions: LaunchRestrictions,
    /// Database selection made on this process's launch, retained on rejoin.
    pub(crate) sqlite: Option<super::sqlite::Launch>,
    /// Where the service's socket really is, which the home's link names while the service holds
    /// it; `None` from the launch until the service answers on it.
    pub(crate) physical_socket: Option<PathBuf>,
    /// Whether a drain may have reached this service. Never retry or join it after that point.
    pub(crate) is_draining: bool,
    /// Whether a service started beside it on an account's home took its place, so a later
    /// daemon's start joins that one, never this one, which it drains.
    pub(crate) is_replaced: bool,
    /// The token, tag and port the service exports its telemetry to the daemon under, which a
    /// later daemon that joins it admits; `None` for a service that exports nowhere.
    pub(crate) telemetry: Option<KeptLaunchTelemetry>,
}

/// The token a lasting service presents with its telemetry exports, the tag its resource carries
/// and the receiver's port it exports to, all fixed at its launch, so a later daemon that joins it
/// reads whether it still exports to that daemon's receiver.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct KeptLaunchTelemetry {
    /// The token, as the exporter presents it after `Bearer `.
    pub(crate) token: String,
    /// The number the launch's resource attributes carry as its tag.
    pub(crate) resource_tag: u64,
    /// The loopback port of the receiver its exporter was set to.
    pub(crate) export_port: u16,
}

/// What a record that does not read still names, each field kept only where it reads by itself:
/// the process, the sockets and the drain marker.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceRecordRemnant {
    /// The process the record kept.
    #[serde(default, deserialize_with = "read_if_whole")]
    pub(crate) process: Option<ProcessRecord>,
    /// The home's own control socket.
    #[serde(default, deserialize_with = "read_if_whole")]
    pub(crate) home_socket: Option<PathBuf>,
    /// Where the service's socket really was.
    #[serde(default, deserialize_with = "read_if_whole")]
    pub(crate) physical_socket: Option<PathBuf>,
    /// None if an earlier shutdown can neither be confirmed nor ruled out.
    #[serde(default, deserialize_with = "read_if_whole")]
    pub(crate) is_draining: Option<bool>,
}

/// A kept record whose text does not read as a record: where and how the read failed, never what
/// it met there, since serde's own message for a wrong type prints the value, and the record holds
/// the launch's live telemetry token.
#[derive(Debug, thiserror::Error)]
#[error("the record does not read as a record: {kind}, at line {line}, column {column}")]
pub(crate) struct UnreadableServiceRecord {
    kind: &'static str,
    line: usize,
    column: usize,
}

/// The record file of the lasting service on one socket of a Codex folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct LastingServiceRecordFile {
    record: PathBuf,
    lock: PathBuf,
}

/// A record file while its Codex folder's lock is held; reads and writes need the hold.
pub(crate) struct LockedServiceRecord {
    file: LastingServiceRecordFile,
    hold: Arc<PrivateFileLock>,
}

impl LastingServiceRecord {
    /// The record of a service of the home whose own control socket is `home_socket`, just
    /// launched as `process` exporting under `telemetry`, before it answers.
    pub(crate) fn launched(
        process: ProcessRecord,
        home_socket: PathBuf,
        telemetry: Option<KeptLaunchTelemetry>,
    ) -> Self {
        Self {
            process,
            home_socket,
            personal_home_key: None,
            restrictions: LaunchRestrictions::default(),
            sqlite: None,
            physical_socket: None,
            is_draining: false,
            is_replaced: false,
            telemetry,
        }
    }
}

impl UnreadableServiceRecord {
    // The failure `error` reports, without its message.
    fn of(error: &serde_json::Error) -> Self {
        let kind = match error.classify() {
            Category::Io => "its bytes could not be read",
            Category::Syntax => "it is not JSON",
            Category::Eof => "it is cut short",
            Category::Data => "it is not of the record's shape",
        };
        Self {
            kind,
            line: error.line(),
            column: error.column(),
        }
    }

    /// Whether `error`, a record's read, failed because its file does not read as a record.
    pub(crate) fn is_cause_of(error: &io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(<dyn Error + Send + Sync + 'static>::is::<UnreadableServiceRecord>)
    }
}

impl LastingServiceRecordFile {
    /// The record file of the service on `codex_home` listening on `socket`, in `data_folder`;
    /// `codex_home` is resolved first, so two spellings of one folder share one record. Fails with
    /// the resolve's error, a missing folder among them, and with `InvalidInput` for a socket path
    /// that names no file.
    pub(crate) fn of_socket(
        data_folder: &Path,
        codex_home: &Path,
        socket: &Path,
    ) -> io::Result<Self> {
        Self::on_resolved_home(data_folder, &real_path(codex_home)?, socket)
    }

    /// The record for a socket on an already resolved home. Its surviving
    /// records remain addressable after removal. Fails on an unnamed socket.
    pub(crate) fn on_resolved_home(
        data_folder: &Path,
        resolved: &Path,
        socket: &Path,
    ) -> io::Result<Self> {
        let socket_name = socket.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "a Codex service's socket path names no file",
            )
        })?;
        let folder = service_record_folder(data_folder).join(provider_home_key(resolved));
        let record = folder.join(format!(
            "{}{RECORD_FILE_SUFFIX}",
            socket_name.to_string_lossy()
        ));
        Ok(Self::at(record))
    }

    /// Where the record's file sits, which a record that does not read is logged by.
    pub(crate) fn path(&self) -> &Path {
        &self.record
    }

    // The record at `record`, with its folder's lock beside it.
    fn at(record: PathBuf) -> Self {
        let lock = record.with_file_name(RECORDS_LOCK_NAME);
        Self { record, lock }
    }

    /// Takes the lock of the Codex folder's records, waiting while another daemon or another
    /// start holds it; blocking, so it runs in `spawn_blocking`. The lock is released when the
    /// answer and every record held through it drop, the holder's crash included. Fails with the
    /// system's error from making the folder, opening the lock file or taking the lock.
    pub(crate) fn lock(&self) -> io::Result<LockedServiceRecord> {
        let lock = PrivateFileLock::acquire(
            &self.lock,
            Instant::now() + CODEX_SERVICE_STARTUP_TIMEOUT,
            &CancellationToken::new(),
        )?;
        Ok(LockedServiceRecord {
            file: self.clone(),
            hold: Arc::new(lock),
        })
    }

    /// Takes the lock of the Codex folder's records as [`Self::lock`] does where that folder is
    /// there; `None` where no record was ever kept for the folder, which a read leaves unmade.
    /// Blocking. Fails as [`Self::lock`] does, and as the folder's read does.
    pub(crate) fn lock_existing(&self) -> io::Result<Option<LockedServiceRecord>> {
        let folder = self
            .lock
            .parent()
            .expect("a record file sits in its folder");
        match std::fs::symlink_metadata(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
            Ok(_folder) => self.lock().map(Some),
        }
    }
}

/// The folder under `data_folder` of every Codex folder's records, which hold each launch's live
/// telemetry token, so no session's agent may read it.
pub(crate) fn service_record_folder(data_folder: &Path) -> PathBuf {
    data_folder.join(RECORD_FOLDER_NAME)
}

/// The key of each Codex folder whose records' folder under `data_folder` holds a record, so a
/// lasting service a daemon started may still run on it; none when no record was ever kept.
/// Blocking. Fails with a folder's read error.
pub(crate) fn recorded_home_keys(data_folder: &Path) -> io::Result<Vec<String>> {
    let mut keys: Vec<String> = recorded_files(data_folder)?
        .iter()
        .filter_map(|file| file.record.parent()?.file_name()?.to_str())
        .filter(|key| is_provider_home_key(key))
        .map(str::to_owned)
        .collect();
    // A folder's records are listed together.
    keys.dedup();
    Ok(keys)
}

/// One record file of each Codex folder that keeps a record under `data_folder`, whose lock and
/// [`LockedServiceRecord::others`] reach the folder's every record; none when no record was ever
/// kept. Blocking. Fails with a folder's read error.
pub(crate) fn one_recorded_file_per_folder(
    data_folder: &Path,
) -> io::Result<Vec<LastingServiceRecordFile>> {
    let mut files = recorded_files(data_folder)?;
    // A folder's records are listed together, and share the folder's one lock.
    files.dedup_by(|file, kept| file.lock == kept.lock);
    Ok(files)
}

impl LockedServiceRecord {
    /// The record file the hold is on.
    pub(crate) fn file(&self) -> &LastingServiceRecordFile {
        &self.file
    }

    /// The record `file` under this hold. Refuses a file from a different Codex folder.
    pub(crate) fn sibling(&self, file: LastingServiceRecordFile) -> io::Result<Self> {
        if self.file.lock != file.lock {
            return Err(io::Error::other(
                "the Codex service's record folder changed",
            ));
        }
        Ok(Self {
            file,
            hold: Arc::clone(&self.hold),
        })
    }

    /// Every other record file kept for the same Codex folder, each under this same hold, so no
    /// second lock is taken while this one is held. Blocking. Fails with the folder's read error.
    pub(crate) fn others(&self) -> io::Result<Vec<Self>> {
        let folder = self
            .file
            .record
            .parent()
            .expect("a record file sits in its folder");
        let mut others = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            let path = entry?.path();
            if is_record_file(&path) && path != self.file.record {
                others.push(self.sibling(LastingServiceRecordFile::at(path))?);
            }
        }
        Ok(others)
    }

    /// The record kept, or `None` when none is. Blocking. Fails with the read's error, and with
    /// `InvalidData` carrying an [`UnreadableServiceRecord`] for a file that does not read as a
    /// record.
    pub(crate) fn read(&self) -> io::Result<Option<LastingServiceRecord>> {
        let Some(text) = std::fs::read(&self.file.record).none_if_missing()? else {
            return Ok(None);
        };
        serde_json::from_slice(&text).map(Some).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                UnreadableServiceRecord::of(&error),
            )
        })
    }

    /// Reads the service before a drain, refusing ambiguous ownership even when another
    /// record of this process is damaged. Fails on a conflicting record or a read error.
    pub(crate) fn read_for_drain(
        &self,
        process: &ProcessRecord,
    ) -> io::Result<LastingServiceRecord> {
        let record = self
            .read()?
            .filter(|record| record.process == *process)
            .ok_or_else(|| io::Error::other("the Codex service's record changed"))?;
        for sibling in self.others()? {
            if sibling.read_remnant()?.process.as_ref() == Some(process) {
                return Err(io::Error::other("the Codex service has two records"));
            }
        }
        Ok(record)
    }

    /// Uses the verified socket when available. Until the first answer the record's basename
    /// names the launched socket in the home's control folder, including a launch beside a
    /// draining service. Refuses an incomplete path.
    pub(crate) fn control_socket(&self, record: &LastingServiceRecord) -> io::Result<PathBuf> {
        let path = if let Some(physical) = &record.physical_socket {
            physical.clone()
        } else {
            let name = self
                .file
                .record
                .file_stem()
                .filter(|name| Path::new(name).file_name() == Some(*name))
                .ok_or(io::ErrorKind::InvalidData)?;
            let parent = record
                .home_socket
                .parent()
                .ok_or(io::ErrorKind::InvalidData)?;
            parent.join(name)
        };
        if !path.is_absolute() || path.file_name().is_none() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(path)
    }

    /// What the kept file still names, for one that does not read as a record; nothing for a
    /// file that is no JSON object or is gone. Blocking. Fails with the read's error.
    pub(crate) fn read_remnant(&self) -> io::Result<ServiceRecordRemnant> {
        let Some(text) = std::fs::read(&self.file.record).none_if_missing()? else {
            return Ok(ServiceRecordRemnant::default());
        };
        Ok(serde_json::from_slice(&text).unwrap_or_default())
    }

    /// Keeps `record` in place of any record kept before, whole or not at all. Blocking. Fails
    /// with the replace's error.
    pub(crate) fn write(&self, record: &LastingServiceRecord) -> io::Result<()> {
        let text = serde_json::to_vec(record).expect("a process record writes as JSON");
        replace_file_atomically(
            &self.file.record,
            &text,
            RECORD_FILE_MODE,
            LeftoverSweep::Unswept,
        )
        .map_err(io::Error::other)
    }

    /// Removes a record still naming the ended process under the existing folder lock.
    /// Fails on a read or removal error, leaving a newer record alone.
    pub(crate) fn remove_if_naming(&self, ended: &ProcessRecord) -> io::Result<()> {
        if self.read()?.is_some_and(|kept| kept.process == *ended) {
            self.remove()?;
        }
        Ok(())
    }

    /// Removes the record, for a service that has ended; a missing record is already gone.
    /// Blocking. Fails with the removal's error.
    pub(crate) fn remove(&self) -> io::Result<()> {
        std::fs::remove_file(&self.file.record)
            .none_if_missing()
            .map(|_removed| ())
    }
}

impl std::fmt::Debug for KeptLaunchTelemetry {
    // The token never reaches a log line or a test's failure.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KeptLaunchTelemetry")
            .field("token", &"<redacted>")
            .field("resource_tag", &self.resource_tag)
            .field("export_port", &self.export_port)
            .finish()
    }
}

// Every record file kept under `data_folder`, of every Codex folder, a folder's records listed
// together; none when no record was ever kept. Blocking. Fails with a folder's read error.
fn recorded_files(data_folder: &Path) -> io::Result<Vec<LastingServiceRecordFile>> {
    let Some(folders) = std::fs::read_dir(service_record_folder(data_folder)).none_if_missing()?
    else {
        return Ok(Vec::new());
    };
    let mut files = Vec::new();
    for folder in folders {
        let folder = folder?;
        // A name that is not UTF-8 is no key the daemon wrote.
        if !folder.file_type()?.is_dir() || folder.file_name().to_str().is_none() {
            continue;
        }
        for entry in std::fs::read_dir(folder.path())? {
            let path = entry?.path();
            if is_record_file(&path) {
                files.push(LastingServiceRecordFile::at(path));
            }
        }
    }
    Ok(files)
}

// Whether `path` names a record file.
fn is_record_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.to_string_lossy().ends_with(RECORD_FILE_SUFFIX))
}

// One field of a record that does not read, kept where it reads whole by itself.
fn read_if_whole<'de, D: Deserializer<'de>, Field: DeserializeOwned>(
    deserializer: D,
) -> Result<Option<Field>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(Field::deserialize(value).ok())
}
