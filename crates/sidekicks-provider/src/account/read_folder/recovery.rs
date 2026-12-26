//! A calibration run's locked ownership record lives beside its directory, so interrupted
//! removal can resume. Only the disk that created the pair can recover it.

use std::fs::{File, TryLockError};
use std::io::{self, ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, RegularFileChange, ReplacementMode,
    check_mount_path, check_private_run_folder, file_facts_of, open_file_identity,
    process_identity, real_path,
};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::missing_entry::MissingEntry as _;
use uuid::Uuid;

use super::{ReadFolder, ReadFolderSelection, compose_reads_folder};
use crate::driver::ProviderDescriptor;

const MARK_SUFFIX: &str = ".calibration";
const MAX_MARK_BYTES: u64 = 4096;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Parents {
    data: DirectoryIdentity,
    calibration: DirectoryIdentity,
    runs: DirectoryIdentity,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    parents: Parents,
    run: DirectoryIdentity,
    id: Uuid,
    mark: EntryIdentity,
    boot_id: String,
}

/// The exclusive hold and the original entries required to retire the record.
pub(super) struct CalibrationMark {
    folder: PathBuf,
    held: HeldFolder,
    file: File,
    facts: FileFacts,
    record: Box<Record>,
}

impl ReadFolder {
    /// Recover abandoned native measurements before this daemon's first calibration.
    /// Missing storage is left absent. Refuse redirected, public or mounted parents.
    pub async fn recover_calibration(data: &Path, provider: &ProviderDescriptor) -> io::Result<()> {
        let names = calibration_runs(provider)?;
        let data = data.to_owned();
        run_on_blocking_thread(move || {
            let Some(held) = HeldFolder::open(&data).none_if_missing()? else {
                return Ok(());
            };
            held.require_named_entry(&data)?;
            let root = real_path(&data)?;
            held.require_named_entry(&root)?;
            let runs = compose_reads_folder(&root, &names);
            sweep(&root, &runs).none_if_missing().map(drop)
        })
        .await
        .map_err(io::Error::from)
    }
}

/// Resolve only the registered provider's own calibration storage.
pub(super) fn calibration_runs(provider: &ProviderDescriptor) -> io::Result<[&'static str; 2]> {
    let selection = provider.guest_calibration.ok_or(ErrorKind::Unsupported)?;
    let folder = selection.folder;
    if !provider.storage_folders.contains(&folder) || !super::is_parent_name(folder) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok([folder, "run"])
}

fn private_identity(path: &Path) -> io::Result<DirectoryIdentity> {
    let identity = DirectoryIdentity::read(path)?;
    check_private_run_folder(path).map_err(io::Error::other)?;
    if identity.is_ambiguous() {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(identity)
}

impl Parents {
    fn read(data: &Path, runs: &Path) -> io::Result<Self> {
        let calibration = runs.parent().ok_or(ErrorKind::InvalidInput)?;
        if calibration.parent() != Some(data) {
            return Err(ErrorKind::InvalidData.into());
        }
        let parents = Self {
            data: DirectoryIdentity::read(data)?,
            calibration: private_identity(calibration)?,
            runs: private_identity(runs)?,
        };
        if parents.data.is_ambiguous() || real_path(runs)? != runs {
            return Err(ErrorKind::InvalidData.into());
        }
        check_mount_path(data, runs)?;
        Ok(parents)
    }
}

fn current_boot() -> io::Result<String> {
    Ok(process_identity(std::process::id())?
        .ok_or(ErrorKind::NotFound)?
        .boot_id
        .into_string())
}

/// Record the original selection before handing the run to its caller. A second
/// name for the marker cannot be used to bypass the lock on the first.
pub(super) fn record(
    root: &Path,
    runs: &Path,
    selected: &ReadFolderSelection,
    id: Uuid,
) -> io::Result<CalibrationMark> {
    let parents = Parents::read(root, runs)?;
    let held = HeldFolder::open(runs)?;
    held.require_identity(runs, parents.runs)?;
    let path = runs.join(id.to_string());
    let run = private_identity(&path)?;
    selected.held()?.require_identity(&path, run)?;
    let name = format!("{id}{MARK_SUFFIX}");
    let mut written = None;
    let published = held.write_regular_file_while(
        runs,
        Path::new(&name),
        ReplacementMode::Exact(0o600),
        |file| {
            let record = Record {
                parents,
                run,
                id,
                mark: open_file_identity(file)?,
                boot_id: current_boot()?,
            };
            serde_json::to_writer(file, &record).map_err(io::Error::other)?;
            written = Some(record);
            Ok(())
        },
        || {
            selected.verify_entry()?;
            Ok(RegularFileChange::Create)
        },
    )?;
    if !published {
        return Err(ErrorKind::AlreadyExists.into());
    }
    held.flush(runs)?;
    let mark = CalibrationMark::open(root, runs, id)?.ok_or(ErrorKind::WouldBlock)?;
    if written.as_ref() != Some(mark.record.as_ref()) {
        return Err(ErrorKind::InvalidData.into());
    }
    selected.held()?.require_identity(&path, mark.record.run)?;
    selected.verify_entry()?;
    Ok(mark)
}

impl CalibrationMark {
    fn open(root: &Path, runs: &Path, id: Uuid) -> io::Result<Option<Self>> {
        let parents = Parents::read(root, runs)?;
        let held = HeldFolder::open(runs)?;
        held.require_identity(runs, parents.runs)?;
        let name = format!("{id}{MARK_SUFFIX}");
        let Some((file, facts)) = parents.runs.open_isolated_file(runs, Path::new(&name))? else {
            return Ok(None);
        };
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
            Ok(()) => {}
        }
        if facts.size > MAX_MARK_BYTES {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let mut bytes = Vec::new();
        (&file).take(facts.size + 1).read_to_end(&mut bytes)?;
        let record: Box<Record> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if record.id != id
            || record.boot_id.is_empty()
            || record.parents != parents
            || record.mark != facts.identity
            || record.run.is_ambiguous()
            || bytes.len() as u64 != facts.size
        {
            return Err(ErrorKind::InvalidData.into());
        }
        let mark = Self {
            folder: runs.to_owned(),
            held,
            file,
            facts,
            record,
        };
        mark.verify()?;
        Ok(Some(mark))
    }

    /// Recheck the private directory chain and locked record immediately before cleanup.
    pub(super) fn verify(&self) -> io::Result<()> {
        let data = self
            .folder
            .ancestors()
            .nth(2)
            .ok_or(ErrorKind::InvalidInput)?;
        let name = self.folder.join(format!("{}{MARK_SUFFIX}", self.record.id));
        self.held
            .require_identity(&self.folder, self.record.parents.runs)?;
        if Parents::read(data, &self.folder)? != self.record.parents
            || sidekicks_platforms::entry_identity(&name)?.identity != self.record.mark
            || file_facts_of(&self.file)? != self.facts
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Keep the lock through removal of this exact marker, after the directory is gone.
    pub(super) fn retire(self) -> io::Result<()> {
        // Persist the run's removal before retiring its only recovery record.
        self.held.flush(&self.folder)?;
        let run = self.folder.join(self.record.id.to_string());
        let name = format!("{}{MARK_SUFFIX}", self.record.id);
        let removed = self.held.remove_regular_file_while(
            &self.folder,
            Path::new(&name),
            &self.file,
            || {
                self.verify()?;
                Ok(sidekicks_platforms::entry_identity(&run)
                    .none_if_missing()?
                    .is_none())
            },
        )?;
        if !removed {
            return Err(ErrorKind::InvalidData.into());
        }
        self.held.flush(&self.folder)
    }

    fn recover(self, boot_id: &str) -> io::Result<()> {
        let path = self.folder.join(self.record.id.to_string());
        if let Some(run) = private_identity(&path).none_if_missing()? {
            // Neither the daemon's exit nor its released lock proves a child's
            // exit. A platform with a fixed boot ID keeps surviving runs.
            let (Ok(previous), Ok(current)) = (
                Uuid::parse_str(&self.record.boot_id),
                Uuid::parse_str(boot_id),
            ) else {
                return Ok(());
            };
            if previous.is_nil() || current.is_nil() || previous == current {
                return Ok(());
            }
            if run != self.record.run {
                return Err(ErrorKind::InvalidData.into());
            }
            let held = HeldFolder::open(&path)?;
            held.require_identity(&path, run)?;
            self.verify()?;
            held.remove_tree(&path, None)?;
        }
        self.retire()
    }
}

/// Examine only canonical UUID markers in the provider's validated private parent.
/// One bad or displaced record leaves the other runs independently recoverable.
pub(super) fn sweep(root: &Path, runs: &Path) -> io::Result<()> {
    Parents::read(root, runs)?;
    let boot_id = current_boot()?;
    for entry in std::fs::read_dir(runs)? {
        let name = entry?.file_name();
        let Some(text) = name
            .to_str()
            .and_then(|name| name.strip_suffix(MARK_SUFFIX))
        else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(text) else {
            continue;
        };
        if !super::is_read_id(id) || id.to_string() != text {
            continue;
        }
        let recovered = CalibrationMark::open(root, runs, id)
            .and_then(|mark| mark.map_or(Ok(()), |mark| mark.recover(&boot_id)));
        if let Err(error) = recovered {
            tracing::warn!(kind = ?error.kind(), "could not recover an abandoned calibration run");
        }
    }
    Ok(())
}
