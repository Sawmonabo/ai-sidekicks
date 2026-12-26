//! File ownership shared by the crash pass and age expiry. A monitor dump has
//! a companion record. Crashpad owns its own metadata beside finalized dumps.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::preview::staging::PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES;
use sidekicks_platforms::{MappedFileSnapshot, StageSelection, atomic_write_target_of};
use sidekicks_store::data_folder::removal::RemovalRoot;
use tokio_util::sync::CancellationToken;
use uuid::{Uuid, Variant, Version};

use super::{DUMP_WORK_UNIT_BYTES, PassControl, REPORT_KEY_FILE_NAME};
use crate::daemon::crash::monitor::{
    CRASH_DUMPS_FOLDER_NAME, DUMP_EXTENSION, PANIC_RECORD_MAX_BYTES, PANIC_RECORD_SUFFIX,
    is_partial_dump_name, partial_dump_name,
};
use crate::daemon::panic_hook::is_panic_record;
use crate::daemon::service_log::CRASH_REPORTS_FOLDER_NAME;
use crate::observability::diagnostic_buckets::files::{DiagnosticFile, DiagnosticFolder};

/// Monitor names come from the daemon's v7 minter. Crashpad uses random UUIDs.
#[derive(Clone, Copy)]
pub(crate) enum DumpWriter {
    Monitor,
    Crashpad,
}

/// A candidate keeps the parent selected by the pass. Open one dump at a time.
pub(super) struct Candidate {
    folder: Arc<DiagnosticFolder>,
    name: String,
    writer: DumpWriter,
}

/// The original files, held across processing and publication.
pub(super) struct Dump {
    folder: Arc<DiagnosticFolder>,
    /// The finished dump selected under the writer lock.
    pub(super) file: DiagnosticFile,
    record: io::Result<Option<DiagnosticFile>>,
}

/// Contiguous, private input for the minidump parser. Only small dumps use the heap.
pub(super) enum DumpBytes {
    /// One work unit or less.
    Memory(Vec<u8>),
    /// A larger dump, backed by a disposable file.
    Disk(MappedFileSnapshot),
}

impl AsRef<[u8]> for DumpBytes {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Memory(bytes) => bytes,
            Self::Disk(bytes) => bytes.as_ref(),
        }
    }
}

impl DumpWriter {
    /// Restrict traversal to the monitor's direct children and Crashpad's final
    /// locations. Its `new` folder can hold a partially written dump.
    pub(crate) fn locations(data: &Path) -> impl Iterator<Item = (PathBuf, Self)> {
        let root = data.join(CRASH_DUMPS_FOLDER_NAME);
        let children = ["pending", "completed", "reports"];
        std::iter::once((root.clone(), Self::Monitor)).chain(
            children
                .into_iter()
                .map(move |name| (root.join(name), Self::Crashpad)),
        )
    }

    /// Whether this writer can have produced the exact finished name.
    pub(crate) fn owns(self, name: &str) -> bool {
        name.rsplit_once('.')
            .is_some_and(|(stem, extension)| extension == DUMP_EXTENSION && self.owns_stem(stem))
    }

    fn owns_stem(self, stem: &str) -> bool {
        let version = match self {
            Self::Monitor => Version::SortRand,
            Self::Crashpad => Version::Random,
        };
        Uuid::try_parse(stem).is_ok_and(|id| {
            id.get_variant() == Variant::RFC4122
                && id.get_version() == Some(version)
                && id.to_string() == stem
        })
    }
}

impl Candidate {
    /// Pass over a vanished dump or one the monitor is still writing.
    pub(super) fn select(self) -> io::Result<Option<Dump>> {
        let Some(file) = self.folder.select(&self.name)? else {
            return Ok(None);
        };
        if !file.lock_if_idle()? {
            return Ok(None);
        }
        let record = match self.writer {
            DumpWriter::Monitor => {
                let (stem, _) = self.name.rsplit_once('.').expect("a dump has an extension");
                self.folder.select(&format!("{stem}{PANIC_RECORD_SUFFIX}"))
            }
            DumpWriter::Crashpad => Ok(None),
        };
        Ok(Some(Dump {
            folder: self.folder,
            file,
            record,
        }))
    }
}

impl Dump {
    /// Use one work unit as the heap limit. Larger dumps need enough free room
    /// for two copies, and must leave the staging floor free on the data volume.
    pub(super) fn read(
        &self,
        data: &RemovalRoot,
        stop: &CancellationToken,
    ) -> io::Result<DumpBytes> {
        if self.file.facts.size <= DUMP_WORK_UNIT_BYTES as u64 {
            return self.file.read(DUMP_WORK_UNIT_BYTES).map(DumpBytes::Memory);
        }
        let folder = data.ensure_diagnostic_folder(&data.path().join(CRASH_REPORTS_FOLDER_NAME))?;
        // Reserve a report temporary name. The fallback unlinks it before copying any data.
        let suffix = getrandom::u32().map_err(io::Error::other)? & 0x00ff_ffff;
        let temporary = format!("{}.{suffix:06x}.tmp", self.report_name().display());
        let reserve = self
            .file
            .facts
            .size
            .max(PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES);
        folder
            .held()?
            .map_file_snapshot(
                folder.path(),
                Path::new(&temporary),
                &self.file.file,
                self.file.facts,
                reserve,
                stop,
            )
            .map(DumpBytes::Disk)
    }

    /// Read the companion selected beside this dump, if present.
    pub(super) fn record(&self) -> io::Result<Option<Vec<u8>>> {
        self.record
            .as_ref()
            .map_err(|error| io::Error::new(error.kind(), error.to_string()))?
            .as_ref()
            .map(|record| record.read(PANIC_RECORD_MAX_BYTES))
            .transpose()
    }

    /// Name the stripped report with the original dump identifier.
    pub(super) fn report_name(&self) -> PathBuf {
        Path::new(&self.file.name).with_extension("json")
    }

    /// A changed dump keeps its companion for a later pass.
    pub(super) fn remove(self, control: &PassControl) -> io::Result<()> {
        if control.remove(&self.folder, &self.file)?
            && let Some(record) = self.record?
        {
            control.remove(&self.folder, &record)?;
        }
        Ok(())
    }
}

/// Only a report built from a known dump has a readable name.
pub(super) fn is_report(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(|stem| {
        DumpWriter::Monitor.owns_stem(stem) || DumpWriter::Crashpad.owns_stem(stem)
    })
}

/// The files in the reports folder that the app itself writes.
pub(crate) fn is_crash_report_file(name: &str) -> bool {
    is_report(name) || is_panic_record(name)
}

/// List only candidate names. Keep cleanup failures without interrupting unrelated removals.
pub(super) fn collect(
    data: &RemovalRoot,
    control: &PassControl,
    failures: &mut Vec<io::Error>,
) -> Vec<Candidate> {
    visit(
        data,
        data.path(),
        StageSelection::Record(REPORT_KEY_FILE_NAME),
        control,
        failures,
        |folder, name| {
            if temporary_target(&name) == Some(REPORT_KEY_FILE_NAME) {
                remove_idle(folder, &name, control)?;
            }
            Ok(())
        },
    );
    visit(
        data,
        &data.path().join(CRASH_REPORTS_FOLDER_NAME),
        StageSelection::Private,
        control,
        failures,
        |folder, name| {
            if (!control.keep && is_crash_report_file(&name))
                || temporary_target(&name).is_some_and(is_crash_report_file)
            {
                remove_idle(folder, &name, control)?;
            }
            Ok(())
        },
    );
    let mut dumps = Vec::new();
    for (path, writer) in DumpWriter::locations(data.path()) {
        let mut held = HashMap::new();
        visit(
            data,
            &path,
            StageSelection::Retirements,
            control,
            failures,
            |folder, name| {
                if writer.owns(&name) {
                    dumps.push(Candidate {
                        folder: Arc::clone(folder),
                        name,
                        writer,
                    });
                } else if matches!(writer, DumpWriter::Monitor) {
                    clean_monitor(folder, &name, &mut held, control)?;
                }
                Ok(())
            },
        );
    }
    dumps
}

// Report a bad folder or child beside the pass and process the remaining locations.
fn visit(
    data: &RemovalRoot,
    path: &Path,
    stages: StageSelection<'_>,
    control: &PassControl,
    failures: &mut Vec<io::Error>,
    mut process: impl FnMut(&Arc<DiagnosticFolder>, String) -> io::Result<()>,
) {
    if !control.current() {
        return;
    }
    let folder = match DiagnosticFolder::open(data, path) {
        Ok(Some(folder)) => Arc::new(folder),
        Ok(None) => return,
        Err(error) => {
            failures.push(error);
            return;
        }
    };
    let entries = match folder.names() {
        Ok(entries) => entries,
        Err(error) => {
            failures.push(error);
            return;
        }
    };
    for entry in entries {
        if !control.current() {
            break;
        }
        if let Err(error) = entry.and_then(|name| {
            if stages.recognizes(&name) {
                let permission = OnceCell::new();
                folder.held()?.remove_idle_stage(
                    folder.path(),
                    Path::new(&name),
                    stages,
                    |_, _| {
                        folder.held()?;
                        Ok(permission.get_or_init(|| control.permission()).is_some())
                    },
                )?;
                return Ok(());
            }
            process(&folder, name)
        }) {
            failures.push(error);
        }
    }
    if let Err(error) = folder.held() {
        failures.push(error);
    }
}

// Tempfile writes a six-character alphanumeric suffix between target and .tmp.
fn temporary_target(name: &str) -> Option<&str> {
    temporary_parts(name).map(|(target, _)| target)
}

fn temporary_parts(name: &str) -> Option<(&str, &str)> {
    let target = atomic_write_target_of(name)?;
    let random = name
        .strip_prefix(target)?
        .strip_prefix('.')?
        .strip_suffix(".tmp")?;
    (random.len() == 6 && random.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .then_some((target, random))
}

// The disk-backed report snapshot requests six lowercase hex digits.
fn is_snapshot_temporary(name: &str) -> bool {
    temporary_parts(name).is_some_and(|(target, random)| {
        is_report(target)
            && random
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    })
}

// A lock failure preserves all the corresponding files and is reported just once.
fn clean_monitor(
    folder: &DiagnosticFolder,
    name: &str,
    held: &mut HashMap<String, bool>,
    control: &PassControl,
) -> io::Result<()> {
    let target = temporary_target(name);
    let is_partial = is_partial_dump_name(name);
    let stem = if is_partial {
        name.split_once('.').map(|(stem, _)| stem)
    } else {
        target.unwrap_or(name).strip_suffix(PANIC_RECORD_SUFFIX)
    };
    let Some(stem) = stem.filter(|stem| DumpWriter::Monitor.owns_stem(stem)) else {
        return Ok(());
    };
    let partial = partial_dump_name(stem);
    if is_partial && partial != name {
        return Ok(());
    }
    let busy = match held.entry(partial) {
        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let result = remove_idle(folder, entry.key(), control);
            entry.insert(!matches!(result, Ok(true)));
            !result?
        }
    };
    if !busy
        && !is_partial
        && (target.is_some()
            || folder
                .select(&format!("{stem}.{DUMP_EXTENSION}"))?
                .is_none())
    {
        remove_idle(folder, name, control)?;
    }
    Ok(())
}

// The lock stays held until the selected name has been removed. A writer awaiting
// that lock checks that it still owns its name before writing.
fn remove_idle(folder: &DiagnosticFolder, name: &str, control: &PassControl) -> io::Result<bool> {
    let selected = match folder.select(name) {
        Ok(Some(selected)) => selected,
        Ok(None) => return Ok(true),
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied && is_snapshot_temporary(name) =>
        {
            // The snapshot creator excludes this selection until it unlinks the
            // reservation. Its mode forbids opening it for reading or locking.
            let permission = OnceCell::new();
            let result = folder.held()?.empty_temporary(
                folder.path(),
                Path::new(name),
                Some(&|_, _| {
                    folder.held()?;
                    Ok(permission.get_or_init(|| control.permission()).is_some())
                }),
            );
            return match result {
                Ok(Some(_)) => Ok(true),
                Ok(None) if matches!(permission.get(), Some(None)) => Ok(false),
                Ok(None) => Err(error),
                Err(gone) if gone.kind() == io::ErrorKind::NotFound => {
                    folder.held()?;
                    Ok(true)
                }
                Err(failure) => Err(failure),
            };
        }
        Err(error) => return Err(error),
    };
    if !selected.lock_if_idle()? {
        return Ok(false);
    }
    control.remove(folder, &selected)
}
