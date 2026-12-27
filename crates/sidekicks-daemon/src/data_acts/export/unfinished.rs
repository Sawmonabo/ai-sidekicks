//! The unfinished marker and record grant cleanup only together. Hold the
//! selected directories and serialize the startup cleanup with new records.

use std::error::Error;
use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::daemon::data::DataExportJobId;
use sidekicks_contracts::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, HeldFolder, entry_identity, open_file_identity,
    rename_without_replacing,
};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::removal::RemovalRoot;

use super::files::ExportFolder;
use super::{ExportError, folder_path};

/// The job id inside a private unfinished export.
pub(super) const UNFINISHED_MARKER_FILE_NAME: &str = ".sidekicks-export-unfinished";

/// The data folder's one outstanding export.
pub(crate) const RUNNING_EXPORT_RECORD_FILE_NAME: &str = "running-export.json";

// One Unicode path, at worst six bytes per escaped code point, and fixed-size identities.
const MAX_RECORD: usize = FILE_PATH_MAX_LEN * 6 + 1024;

/// An erase must wait for a cut-short export to release this data folder.
/// Admission already prevents another export while the erase is pending.
pub(crate) async fn wait_for_export_cleanup(data: &RemovalRoot) {
    drop(RECORD.acquire(data.path().to_owned()).await);
}

// Startup can still be clearing the previous folder after the socket binds.
static RECORD: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RunningExportRecord {
    folder: FilesystemPath,
    job_id: DataExportJobId,
    directory: DirectoryIdentity,
    marker: EntryIdentity,
}

// Keep the original file alive until it is no longer necessary to distinguish it
// from a replacement at the record path.
struct Record {
    data: RemovalRoot,
    file: File,
    bytes: Vec<u8>,
    _hold: KeyHold<'static, PathBuf>,
}

/// The marked export selected at creation or recovered under the data lock.
/// A completed or canceled job leaves its contents and clears the marker.
pub(crate) struct CutShortExport {
    record: Record,
    path: PathBuf,
    held: Arc<HeldFolder>,
    expected: RunningExportRecord,
    marker: File,
}

/// Write the record before publishing the marker. Refuse any occupied name.
/// No data files are written until both private records exist.
pub(super) async fn record_running_export(
    data: &RemovalRoot,
    folder: &ExportFolder,
    job_id: DataExportJobId,
) -> Result<CutShortExport, ExportError> {
    let data = data.clone();
    let folder = folder.clone();
    let hold = RECORD.acquire(data.path().to_owned()).await;
    tokio::task::spawn_blocking(move || {
        folder.verify()?;
        let path = folder.path;
        let held = folder.held;
        let mut marker = held.stage_private_record(
            &path.join(UNFINISHED_MARKER_FILE_NAME),
            job_id.to_string().as_bytes(),
        )?;
        let expected = RunningExportRecord {
            folder: folder_path(&path),
            job_id,
            directory: DirectoryIdentity::read(&path)?,
            marker: open_file_identity(marker.file())?,
        };
        let bytes = serde_json::to_vec(&expected)?;
        let mut stage = data
            .held()?
            .stage_private_record(&data.path().join(RUNNING_EXPORT_RECORD_FILE_NAME), &bytes)?;
        let id = open_file_identity(stage.file())?;
        stage.publish_new_while(Path::new(RUNNING_EXPORT_RECORD_FILE_NAME), || data.verify())?;
        stage.keep();
        data.held()?.flush(data.path())?;
        let (file, current) =
            read_record(&data)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        if open_file_identity(&file)? != id || current != bytes {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        let record = Record {
            data,
            file,
            bytes,
            _hold: hold,
        };
        if let Err(error) = marker.publish_new_while(Path::new(UNFINISHED_MARKER_FILE_NAME), || {
            held.require_identity(&path, expected.directory)
        }) {
            record.forget()?;
            return Err(error.into());
        }
        marker.keep();
        held.flush(&path)?;
        let marker = read_marker(&path, &held, &expected)?;
        Ok(CutShortExport {
            record,
            path,
            held,
            expected,
            marker,
        })
    })
    .await
    .map_err(ExportError::Interrupted)?
}

fn read_record(data: &RemovalRoot) -> io::Result<Option<(File, Vec<u8>)>> {
    let held = data.held()?;
    let name = Path::new(RUNNING_EXPORT_RECORD_FILE_NAME);
    let Some((file, _)) = held.open_isolated_file(data.path(), name)? else {
        return Ok(None);
    };
    held.verify_record_target(data.path(), name, Some(&file))?;
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_RECORD as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECORD {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some((file, bytes)))
}

impl Record {
    fn current(&self) -> io::Result<bool> {
        let Some((current, bytes)) = read_record(&self.data)? else {
            return Ok(false);
        };
        Ok(open_file_identity(&current)? == open_file_identity(&self.file)? && bytes == self.bytes)
    }

    fn forget(self) -> io::Result<()> {
        let name = Path::new(RUNNING_EXPORT_RECORD_FILE_NAME);
        let held = self.data.held()?;
        let removed =
            held.remove_regular_file_while(self.data.path(), name, &self.file, || self.current())?;
        if !removed {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.flush(self.data.path())
    }
}

// Even on a disk which can reuse directory numbers, require independent
// ownership evidence from the original marker, its private grant and job id.
fn read_marker(path: &Path, held: &HeldFolder, expected: &RunningExportRecord) -> io::Result<File> {
    held.require_identity(path, expected.directory)?;
    let name = Path::new(UNFINISHED_MARKER_FILE_NAME);
    let (marker, facts) = held
        .open_isolated_file(path, name)?
        .ok_or(io::ErrorKind::NotFound)?;
    held.verify_private_file(path, &marker)?;
    let id = expected.job_id.to_string();
    let mut bytes = Vec::new();
    (&marker)
        .take(id.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    if facts.identity != expected.marker || bytes != id.as_bytes() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(marker)
}

/// Before the socket binds, release a verified unfinished folder's name without
/// replacing an existing sibling. A previously set-aside folder can resume cleanup.
pub(crate) async fn set_aside_cut_short_export(data: &RemovalRoot) -> Option<CutShortExport> {
    let data = data.clone();
    let hold = RECORD.acquire(data.path().to_owned()).await;
    match tokio::task::spawn_blocking(move || recover(data, hold))
        .await
        .map_err(io::Error::other)
        .and_then(std::convert::identity)
    {
        Ok(selected) => selected,
        Err(error) => {
            tracing::warn!(
                error = &error as &dyn Error,
                "could not select an interrupted export for cleanup"
            );
            None
        }
    }
}

fn recover(
    data: RemovalRoot,
    hold: KeyHold<'static, PathBuf>,
) -> io::Result<Option<CutShortExport>> {
    let Some((file, bytes)) = read_record(&data)? else {
        return Ok(None);
    };
    let expected: RunningExportRecord = serde_json::from_slice(&bytes)?;
    let record = Record {
        data,
        file,
        bytes,
        _hold: hold,
    };
    let path = Path::new(expected.folder.as_str());
    let name = path
        .file_name()
        .filter(|_| path.is_absolute())
        .ok_or(io::ErrorKind::InvalidInput)?;
    let mut aside_name = name.to_owned();
    aside_name.push(format!(".cut-short-{}", expected.job_id));
    let aside = path.with_file_name(aside_name);
    let Some((held, marker)) = select(path, &aside, &expected)? else {
        // No matching marked directory remains. Never attach a marker to a replacement.
        record.forget()?;
        return Ok(None);
    };
    Ok(Some(CutShortExport {
        record,
        path: aside,
        held,
        expected,
        marker,
    }))
}

fn select(
    path: &Path,
    aside: &Path,
    expected: &RunningExportRecord,
) -> io::Result<Option<(Arc<HeldFolder>, File)>> {
    for candidate in [aside, path] {
        let Some(entry) = entry_identity(candidate).none_if_missing()? else {
            continue;
        };
        if !entry.is_folder || entry.directory_identity(candidate)? != expected.directory {
            continue;
        }
        let held = Arc::new(HeldFolder::open_stored(candidate, candidate)?);
        let Some(marker) = read_marker(candidate, &held, expected).none_if_missing()? else {
            continue;
        };
        if candidate == path {
            rename_without_replacing(path, aside)?;
            held.require_identity(aside, expected.directory)?;
        }
        return Ok(Some((held, marker)));
    }
    Ok(None)
}

impl CutShortExport {
    /// Finish a successful or canceled export, leaving its files intact.
    pub(super) async fn finish(self) -> Result<(), ExportError> {
        tokio::task::spawn_blocking(move || self.clear(false))
            .await
            .map_err(ExportError::Interrupted)??;
        Ok(())
    }

    /// Discard an interrupted or failed export. A failure before the marker
    /// is removed leaves the record for a later recovery.
    pub(crate) async fn remove(self) {
        let path = self.path.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || self.clear(true))
            .await
            .map_err(io::Error::other)
            .and_then(std::convert::identity)
        {
            tracing::warn!(folder = %path.display(), error = &error as &dyn Error, "could not remove an unfinished export");
        }
    }

    fn clear(self, discard: bool) -> io::Result<()> {
        let path = &self.path;
        let held = &self.held;
        let verify = || {
            let current = read_marker(path, held, &self.expected)?;
            if open_file_identity(&current)? != open_file_identity(&self.marker)?
                || !self.record.current()?
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(true)
        };
        verify()?;
        if discard {
            let entries = HeldFolder::open_stored(path, path)?;
            entries.require_identity(path, self.expected.directory)?;
            for name in entries.entry_names()? {
                let name = name?;
                if name == UNFINISHED_MARKER_FILE_NAME {
                    continue;
                }
                let child = path.join(&name);
                let entry = entry_identity(&child)?;
                if entry.is_folder {
                    let folder = HeldFolder::open_stored(path, &child)?;
                    verify()?;
                    folder.require_identity(&child, entry.directory_identity(&child)?)?;
                    folder.remove_tree(&child, None)?;
                } else {
                    let name = Path::new(&name);
                    let (file, facts) = held
                        .open_isolated_file(path, name)?
                        .ok_or(io::ErrorKind::NotFound)?;
                    if entry.identity != facts.identity
                        || !held.remove_regular_file_while(path, name, &file, verify)?
                    {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
            }
        }
        if !held.remove_regular_file_while(
            path,
            Path::new(UNFINISHED_MARKER_FILE_NAME),
            &self.marker,
            verify,
        )? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.flush(path)?;
        if discard {
            held.remove_empty(path)?;
        }
        self.record.forget()
    }
}
