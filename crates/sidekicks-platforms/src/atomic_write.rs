//! Writes a file so that a crash at any moment leaves it whole or as it was, never half written: a
//! temporary file beside it is written and flushed to disk, then renamed over the target or
//! moved to an unoccupied name. A write for a record that lives only while
//! its process does skips the flush, so a process crash still leaves the file whole or as it was,
//! while a system crash or power loss may leave it empty or partial. In a folder a sweep of
//! leftovers covers, the temporary file is held locked from its creation until it takes the
//! target's name, so the sweep never takes a live write's. Flushing the folder, which makes the
//! rename itself durable, is the caller's.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::held_file::{AtomicLeftover, TemporaryAccess};
use crate::regular_write::{WritePermissions, write_regular_file};
use crate::{
    DaemonRunFolder, EntryIdentity, HeldFolder, HeldTemporary, RegularFileChange, ReplacementMode,
    flush_open_file,
};

/// The suffix of the temporary file a write makes before its rename, which a watch for renamed
/// records leaves out.
pub(crate) const TEMPORARY_SUFFIX: &str = ".tmp";

// Only one app edit may replace an open file at a time, including through aliases.
// No lock on this set spans a filesystem call. Creation is already exclusive.
static PUBLISHING: Mutex<Vec<EntryIdentity>> = Mutex::new(Vec::new());

/// Holds the original file against competing app publications until the write ends.
pub(crate) struct Publishing<'a> {
    file: &'a File,
    facts: crate::FileFacts,
    mode: u32,
}

/// Which publication a conditional write permits.
#[derive(Clone, Copy)]
pub enum ConditionalWrite<'file> {
    /// Add a missing file with the given mode less the umask. On Windows, an owner-only
    /// mode requests a protected file. Shared files inherit directory permissions.
    Create(u32),
    /// Publish a private app record, replacing only the selected personal file
    /// or creating only if absent. Check owner-only access before writing.
    Private(Option<&'file File>),
    /// Create a private record in a mixed directory. Include its target name
    /// in the stage so recovery can distinguish it from other writers.
    CreatePrivateRecord,
    /// Replace this exact file, preserving its mode and, on Windows, its owner and DACL.
    Replace(&'file File),
    /// Also require the staged owner and access to match. On Unix refuse a changed
    /// group or mode, an extended ACL or inheritance that cannot be verified.
    ReplacePreservingAccess(&'file File),
}

/// Why a crash-safe write failed; the target keeps its old contents, or stays absent.
#[derive(Debug, thiserror::Error)]
#[error("{failure}{}", removal_note(.removal_failure.as_ref()))]
pub struct AtomicWriteError {
    /// Making, locking, writing, flushing or renaming the temporary file failed, or, for a
    /// write its check refused, removing it.
    #[source]
    pub failure: io::Error,
    /// Removing the temporary file after that failure failed too.
    pub removal_failure: Option<io::Error>,
}

/// Whether a sweep of leftovers covers a write's target folder, which decides whether the write
/// holds its temporary file locked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftoverSweep {
    /// A sweep removes leftovers there, so the temporary file is held locked from its creation
    /// until it takes the target's name, and the sweep never takes a live write's.
    Swept,
    /// No sweep runs there, so the temporary file takes no lock, which would guard nothing and
    /// which some file systems refuse.
    Unswept,
}

/// A private run-folder publication. A stop in progress uses the status name
/// without waiting for disk flushes at each step.
#[derive(Clone, Copy)]
pub enum RunFile {
    /// The token of the bound gateway.
    Token,
    /// A failure that clients can read after the service exits.
    Status,
    /// Progress that matters only while the service lives.
    Stopping,
    /// The last deliberate stop, observed by already running desktop clients.
    ManualStop,
    /// The bound socket of the terminal bridge.
    BridgeAddress,
    /// The Windows CLI used to reach the service from a distribution.
    BridgeProgram,
}

/// A published record awaiting the directory flush. Keep the bridge address
/// open across the rename until the listener can take ownership of it.
pub struct RunFilePublication {
    parent: HeldFolder,
    address: Option<File>,
}

/// The address entry owned by one terminal listener. Drop removes only that
/// unchanged entry, with its file held open to prevent identity reuse.
pub struct PublishedAddress {
    run: DaemonRunFolder,
    parent: HeldFolder,
    file: File,
    facts: crate::FileFacts,
}

impl RunFile {
    /// The direct child name shared by publication and discovery.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Token => DaemonRunFolder::TOKEN_FILE_NAME,
            Self::Status | Self::Stopping => DaemonRunFolder::STATUS_FILE_NAME,
            Self::ManualStop => "manual-stop",
            Self::BridgeAddress => "bridge.address",
            Self::BridgeProgram => "bridge.program",
        }
    }

    /// The destination in this instance's run folder.
    pub fn path(self, run: &DaemonRunFolder) -> PathBuf {
        run.folder_path.join(self.name())
    }

    /// Stage with private access before writing, then replace the name atomically.
    /// Return a publication when a directory flush is due. Refuse an unsafe
    /// or displaced destination, a competing writer or a filesystem failure.
    pub fn replace(
        self,
        run: &DaemonRunFolder,
        contents: &[u8],
    ) -> Result<Option<RunFilePublication>, AtomicWriteError> {
        self.replace_while(run, contents, || Ok(true))
    }

    /// As in [Self::replace], but skip a superseded stop before the final rename.
    pub(crate) fn replace_while(
        self,
        run: &DaemonRunFolder,
        contents: &[u8],
        current: impl FnOnce() -> io::Result<bool>,
    ) -> Result<Option<RunFilePublication>, AtomicWriteError> {
        let parent = run
            .hold_private_if_present()
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let target = self.path(run);
        let name = Path::new(self.name());
        let selected = parent.open_isolated_file(&run.folder_path, name)?;
        let original = if let Some((file, facts)) = &selected {
            run.verify_file(&parent, &target, file)?;
            let hold = Publishing::take(file)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::WouldBlock))?;
            if hold.facts != *facts {
                return Err(io::Error::from(io::ErrorKind::InvalidData).into());
            }
            Some(hold)
        } else {
            None
        };
        let permissions = WritePermissions::RunFile(self);
        let mut address = None;
        let mut superseded = false;
        let written = write_regular_file(
            &run.folder_path,
            name,
            permissions,
            Some(&parent),
            |file| {
                if matches!(self, Self::BridgeAddress) {
                    address = Some(file.try_clone()?);
                }
                file.write_all(contents)
            },
            || {
                run.verify_parent(&parent)?;
                Ok(if original.is_some() {
                    RegularFileChange::Replace
                } else {
                    RegularFileChange::Create
                })
            },
            |_| {
                if let Some(hold) = &original {
                    run.verify_file(&parent, &target, hold.file)?;
                    if !hold.permits(&target)? {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                }
                superseded = !current()?;
                Ok(!superseded)
            },
        )?;
        if superseded {
            return Ok(None);
        }
        if !written {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        Ok(permissions
            .should_flush()
            .then_some(RunFilePublication { parent, address }))
    }
}

impl RunFilePublication {
    /// Confirm the listener's address if present, then flush the selected folder.
    /// Fail on displacement or I/O error, removing only a confirmed address.
    pub fn finish(self, run: &DaemonRunFolder) -> io::Result<Option<PublishedAddress>> {
        let Some(stage) = self.address else {
            self.parent.flush(&run.folder_path)?;
            return Ok(None);
        };
        let address = RunFile::BridgeAddress;
        let (file, facts) = self
            .parent
            .open_isolated_file(&run.folder_path, Path::new(address.name()))?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts.identity != crate::open_file_identity(&stage)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // Windows can settle a file's write time when the last writer closes.
        drop(stage);
        run.verify_file(&self.parent, &address.path(run), &file)?;
        let facts = crate::file_facts_of(&file)?;
        let owned = PublishedAddress {
            run: run.clone(),
            parent: self.parent,
            file,
            facts,
        };
        owned.parent.flush(&run.folder_path)?;
        Ok(Some(owned))
    }
}

impl Drop for PublishedAddress {
    fn drop(&mut self) {
        if let Err(error) = self.run.remove_selected_file(
            &self.parent,
            &RunFile::BridgeAddress.path(&self.run),
            &self.file,
            self.facts,
        ) && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the terminal address could not be removed"
            );
        }
    }
}

/// Replaces `target` with `contents`, a new file made with `mode` less the umask (unused on
/// Windows), written through a temporary file `<name>.<random>.tmp` beside it, held locked only
/// where `sweep` says a sweep covers the folder. `target` ends in a file name and its folder
/// exists. Blocks; a failure removes the temporary file and leaves the old file in place.
pub fn replace_file_atomically(
    target: &Path,
    contents: &[u8],
    mode: u32,
    sweep: LeftoverSweep,
) -> Result<(), AtomicWriteError> {
    let temporary = write_temporary(
        target,
        contents,
        mode,
        sweep,
        true,
        <File as Write>::write_all,
    )?;
    publish_temporary(temporary, target, RegularFileChange::Replace)
}

/// Replaces `target` with `contents` as [`replace_file_atomically`] does, but with no flush of the
/// temporary file: a process crash still leaves the target whole or as it was, but a system crash
/// or power loss may leave it empty or partial, so its readers take bytes that do not parse as no
/// record. Blocks; a failure removes the temporary file and leaves the old file in place.
pub fn replace_file_atomically_without_flush(
    target: &Path,
    contents: &[u8],
    mode: u32,
    sweep: LeftoverSweep,
) -> Result<(), AtomicWriteError> {
    let temporary = write_temporary(
        target,
        contents,
        mode,
        sweep,
        false,
        <File as Write>::write_all,
    )?;
    publish_temporary(temporary, target, RegularFileChange::Replace)
}

/// Stage through the selected parent, then check the contents and destination before
/// publication. Check the original file and readiness again after staging checks.
/// Pass the staged identity to the last check so a durable intent can name this file.
/// Return the published identity or `None` for a changed file, concurrent
/// app edit or competing creation. Blocks and fails on filesystem errors.
pub fn write_file_atomically_while(
    target: &Path,
    contents: &[u8],
    parent: &HeldFolder,
    publication: ConditionalWrite<'_>,
    is_current: impl FnOnce() -> io::Result<bool>,
    ready: impl FnOnce(EntryIdentity) -> bool,
) -> Result<Option<EntryIdentity>, AtomicWriteError> {
    let folder = target
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let name = Path::new(
        target
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
    );
    parent.require_named_entry(folder)?;
    let selected = match publication {
        ConditionalWrite::Create(_) => None,
        ConditionalWrite::CreatePrivateRecord => {
            parent.verify_record_target(folder, name, None)?;
            None
        }
        ConditionalWrite::Private(file) => {
            parent.verify_record_target(folder, name, file)?;
            file
        }
        ConditionalWrite::Replace(file) | ConditionalWrite::ReplacePreservingAccess(file) => {
            Some(file)
        }
    };
    let original = if let Some(file) = selected {
        let Some(hold) = Publishing::take(file)? else {
            return Ok(None);
        };
        Some(hold)
    } else {
        None
    };
    let staged = std::cell::OnceCell::new();
    let written = write_regular_file(
        folder,
        name,
        WritePermissions::Conditional(publication, None),
        Some(parent),
        |file| {
            staged
                .set(crate::open_file_identity(file)?)
                .expect("one staged file");
            file.write_all(contents)
        },
        || {
            if !is_current()? {
                return Ok(RegularFileChange::Skip);
            }
            Ok(if selected.is_some() {
                RegularFileChange::Replace
            } else {
                RegularFileChange::Create
            })
        },
        |mode| {
            if let ConditionalWrite::Private(file) = publication {
                parent.verify_record_target(folder, name, file)?;
            } else if matches!(publication, ConditionalWrite::CreatePrivateRecord) {
                parent.verify_record_target(folder, name, None)?;
            } else if let Some(original) = &original
                && !matches!(mode, ReplacementMode::Exact(bits) if bits == original.mode)
            {
                return Ok(false);
            }
            if let Some(original) = &original
                && !original.permits(target)?
            {
                return Ok(false);
            }
            Ok(ready(*staged.get().expect("the file was staged")))
        },
    )?;
    Ok(staged.into_inner().filter(|_| written))
}

impl HeldFolder {
    /// Stage an empty file to check replacement access without publishing it.
    /// Staging and file cleanup errors propagate, but removal of an empty staging
    /// directory is best effort.
    pub fn can_replace_preserving_access(&self, file: &File) -> io::Result<bool> {
        let mut permitted = false;
        write_file_atomically_while(
            &crate::read_descriptor_path(file)?,
            &[],
            self,
            ConditionalWrite::ReplacePreservingAccess(file),
            || Ok(true),
            |_| {
                permitted = true;
                false
            },
        )
        .map_err(io::Error::other)?;
        Ok(permitted)
    }
}

impl<'a> Publishing<'a> {
    /// Hold this file against other app edits until publication or cleanup.
    pub(crate) fn take(file: &'a File) -> io::Result<Option<Self>> {
        let facts = crate::file_facts_of(file)?;
        let mode = crate::file_mode_of(file)?;
        let mut publishing = PUBLISHING.lock().unwrap_or_else(PoisonError::into_inner);
        if publishing.contains(&facts.identity) {
            return Ok(None);
        }
        publishing.push(facts.identity);
        Ok(Some(Self { file, facts, mode }))
    }

    /// Check the selected handle and its name immediately before replacing it.
    pub(crate) fn permits(&self, target: &Path) -> io::Result<bool> {
        if self.facts.link_count != 1
            || crate::file_mode_of(self.file)? != self.mode
            || crate::file_facts_of(self.file)? != self.facts
        {
            return Ok(false);
        }
        match crate::entry_identity::require_named_entry(target, self.file) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

impl Drop for Publishing<'_> {
    fn drop(&mut self) {
        PUBLISHING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|identity| *identity != self.facts.identity);
    }
}

/// Makes `target` holding `contents` as [`replace_file_atomically`] writes it, its temporary file
/// held locked only where `sweep` says a sweep covers the folder, unless a file already stands
/// there: then it fails with `io::ErrorKind::AlreadyExists` and leaves that file as it is. Blocks;
/// a failure removes the temporary file.
pub fn create_file_atomically(
    target: &Path,
    contents: &[u8],
    mode: u32,
    sweep: LeftoverSweep,
) -> Result<(), AtomicWriteError> {
    create_file_atomically_through(target, contents, mode, sweep, <File as Write>::write_all)
}

/// Remove abandoned writes for selected targets. Live writers hold their
/// temporaries locked and are skipped. Blocks and reports each failure.
pub fn remove_atomic_write_leftovers(
    folder: &Path,
    is_target: impl Fn(&str) -> bool,
) -> Vec<io::Error> {
    let parent = match HeldFolder::open_stored(folder, folder) {
        Ok(parent) => parent,
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(failure) => return vec![failure],
    };
    sweep_leftovers(&parent, folder, is_target, None, |_| Ok(()))
}

impl HeldFolder {
    /// Require the selected temporary names to be gone before recording a
    /// successful sweep. Report live writers as busy and retain each failure.
    pub fn remove_atomic_write_leftovers(
        &self,
        folder: &Path,
        is_target: impl Fn(&str) -> bool,
    ) -> Vec<io::Error> {
        let confirm = |name: &Path| match crate::entry_identity(&folder.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(io::ErrorKind::ResourceBusy.into()),
        };
        sweep_leftovers(self, folder, is_target, None, confirm)
    }
}

/// List only a held folder's selected targets. Recheck an exclusive owner's
/// authority at removal and report listing, removal and confirmation failures.
pub(crate) fn sweep_leftovers(
    parent: &HeldFolder,
    folder: &Path,
    is_target: impl Fn(&str) -> bool,
    exclusive: Option<&dyn Fn() -> io::Result<bool>>,
    after: impl Fn(&Path) -> io::Result<()>,
) -> Vec<io::Error> {
    // Retrying a strict sweep must start at the beginning. A duplicated
    // descriptor would share its directory offset with the original.
    let entries = HeldFolder::open_stored(folder, folder).and_then(|listing| {
        crate::regular_write::verify_parent(Some(parent), folder, &listing.folder)?;
        listing.entry_names()
    });
    let entries = match entries {
        Ok(entries) => entries,
        Err(failure) => return vec![failure],
    };
    let mut failures = Vec::new();
    for entry in entries {
        let name = match entry {
            Ok(entry) => entry,
            Err(failure) => {
                failures.push(failure);
                break;
            }
        };
        if let Some(selected) = name
            .to_str()
            .and_then(|name| AtomicLeftover::select(name, &is_target))
        {
            let name = Path::new(&name);
            let removed = parent.remove_atomic_leftover(folder, name, selected, exclusive);
            match removed {
                #[cfg(unix)]
                Ok(crate::held_file::LeftoverRemoval::UnclaimedEmpty) => {}
                Ok(_) => {
                    if let Err(failure) = after(name) {
                        failures.push(failure);
                    }
                }
                Err(failure) => failures.push(failure),
            }
        }
    }
    if let Err(error) = parent.require_named_entry(folder) {
        failures.push(error);
    }
    failures
}

/// The file name of the target a crash-safe write's temporary file named `file_name` is for, as
/// [`replace_file_atomically`] names it; `None` for a name no such write makes.
pub fn atomic_write_target_of(file_name: &str) -> Option<&str> {
    match AtomicLeftover::select(file_name, |_| true)? {
        AtomicLeftover::File(target) => Some(target),
        AtomicLeftover::Retirement => None,
    }
}

// `create_file_atomically`, its temporary file filled by `write`.
fn create_file_atomically_through(
    target: &Path,
    contents: &[u8],
    mode: u32,
    sweep: LeftoverSweep,
    write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<(), AtomicWriteError> {
    let temporary = write_temporary(target, contents, mode, sweep, true, write)?;
    publish_temporary(temporary, target, RegularFileChange::Create)
}

fn publish_temporary(
    temporary: HeldTemporary,
    target: &Path,
    change: RegularFileChange,
) -> Result<(), AtomicWriteError> {
    let temporary_folder = temporary
        .path()
        .parent()
        .expect("a temporary has a parent")
        .to_owned();
    temporary
        .finish(target, || {
            let folder = target_folder(target)?;
            if temporary_folder != crate::real_path(folder)? {
                return Err(io::ErrorKind::NotFound.into());
            }
            Ok(change)
        })
        .map(|_| ())
}

fn target_folder(target: &Path) -> io::Result<&Path> {
    let folder = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    })
}

// Resolve ordinary callers' directory links, then use that selection
// throughout. A name without a parent component is in the working directory.
fn write_temporary(
    target: &Path,
    contents: &[u8],
    mode: u32,
    sweep: LeftoverSweep,
    should_flush: bool,
    write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
) -> Result<HeldTemporary, AtomicWriteError> {
    let resolved = crate::real_path(target_folder(target)?)?;
    let parent = HeldFolder::open(&resolved)?;
    let name = target.file_name().expect("the target has a name");
    let temporary = parent.stage_temporary(
        &resolved.join(name),
        TemporaryAccess::Mode(mode),
        sweep,
        should_flush,
    )?;
    temporary.fill(contents, should_flush, write)
}

impl HeldFolder {
    /// Publish with the requested mode. Return the new handle or none
    /// on a skip. Fail on a collision, write or cleanup error.
    pub fn write_swept_file_while(
        &self,
        target: &Path,
        contents: &[u8],
        mode: u32,
        check: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> Result<Option<File>, AtomicWriteError> {
        self.publish_swept_while(target, contents, TemporaryAccess::Mode(mode), check)
    }

    /// Lock and fill a sibling with the selected access before publication.
    /// Keep cleanup failures alongside the original write failure.
    pub(crate) fn publish_swept_while(
        &self,
        target: &Path,
        contents: &[u8],
        access: TemporaryAccess,
        check: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> Result<Option<File>, AtomicWriteError> {
        let temporary = self
            .stage_temporary(target, access, LeftoverSweep::Swept, true)?
            .fill(contents, true, <File as Write>::write_all)?;
        // Keep the original file alive after finish unlocks it, through confirmation.
        let published = match temporary.file.try_clone() {
            Ok(file) => file,
            Err(error) => return Err(temporary.failed(error)),
        };
        Ok(temporary.finish(target, check)?.then_some(published))
    }

    /// Stage a locked record in a dedicated private directory. Fail on
    /// an unsafe selection, write or flush error.
    pub fn stage_private_record(
        &self,
        target: &Path,
        contents: &[u8],
    ) -> Result<HeldTemporary, AtomicWriteError> {
        let temporary =
            self.stage_temporary(target, TemporaryAccess::Private, LeftoverSweep::Swept, true)?;
        temporary.fill(contents, true, <File as Write>::write_all)
    }

    fn stage_temporary(
        &self,
        target: &Path,
        access: TemporaryAccess,
        sweep: LeftoverSweep,
        flush: bool,
    ) -> Result<HeldTemporary, AtomicWriteError> {
        let name = target
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let folder = target.parent().expect("a target name has a directory");
        HeldTemporary::create_with(self, folder, access, sweep, || {
            temporary_for(folder, name, TEMPORARY_SUFFIX, |child| {
                self.create_temporary(folder, child, access, flush)
            })
        })
    }
}

/// Retain the target in a temporary name. Retry collisions and propagate creation errors.
pub(crate) fn temporary_for<T>(
    folder: &Path,
    name: &std::ffi::OsStr,
    suffix: &str,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<(T, PathBuf)> {
    let mut prefix = name.to_owned();
    prefix.push(".");
    // TempPath must never remove a replacement after a lock or write failure.
    let temporary = tempfile::Builder::new()
        .prefix(&prefix)
        .suffix(suffix)
        .disable_cleanup(true)
        .make_in(folder, |path| {
            let child = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            create(Path::new(child))
        })?;
    let (entry, path) = temporary.into_parts();
    Ok((entry, path.to_path_buf()))
}

impl HeldTemporary {
    fn fill(
        mut self,
        contents: &[u8],
        should_flush: bool,
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> Result<Self, AtomicWriteError> {
        let written = write(&mut self.file, contents).and_then(|()| {
            if should_flush {
                flush_open_file(&self.file)?;
            }
            Ok(())
        });
        match written {
            Ok(()) => Ok(self),
            Err(failure) => Err(self.failed(failure)),
        }
    }
}

fn removal_note(removal_failure: Option<&io::Error>) -> String {
    removal_failure.map_or_else(String::new, |removal_failure| {
        format!(", and removing the temporary file failed: {removal_failure}")
    })
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File, TryLockError};
    use std::io::{self, Write};

    use rstest::rstest;

    use super::{
        ConditionalWrite, LeftoverSweep, create_file_atomically_through,
        remove_atomic_write_leftovers, replace_file_atomically, write_file_atomically_while,
    };

    #[test]
    fn a_failed_or_refused_replace_preserves_the_target_and_cleans_up() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let target = scratch.path().join("target");
        fs::create_dir(&target).expect("the target folder is made");
        fs::write(target.join("kept"), b"kept").expect("the target's file is written");

        let failure = replace_file_atomically(&target, b"new", 0o600, LeftoverSweep::Unswept)
            .expect_err("a file cannot replace a folder");

        assert!(failure.removal_failure.is_none());
        assert_eq!(
            fs::read(target.join("kept")).expect("the target's file reads"),
            b"kept"
        );
        assert_eq!(
            fs::read_dir(scratch.path())
                .expect("the scratch folder lists")
                .count(),
            1
        );

        fs::remove_dir_all(&target).expect("the target folder is removed");
        fs::write(&target, b"theirs").expect("the competing file is written");

        let original = File::open(&target).expect("the competing file opens");
        let is_written = write_file_atomically_while(
            &target,
            b"ours",
            &crate::HeldFolder::open(scratch.path()).expect("the folder opens"),
            ConditionalWrite::Replace(&original),
            || Ok(false),
            |_| true,
        )
        .expect("a refused write is no failure");

        assert!(is_written.is_none());
        assert_eq!(
            fs::read(&target).expect("the competing file reads"),
            b"theirs"
        );
        assert_eq!(
            fs::read_dir(scratch.path())
                .expect("the scratch folder lists")
                .count(),
            1
        );
    }

    // A write the disk refuses partway: half the contents, then a failure.
    fn write_half_then_fail(file: &mut File, contents: &[u8]) -> io::Result<()> {
        file.write_all(&contents[..contents.len() / 2])?;
        Err(io::Error::from(io::ErrorKind::StorageFull))
    }

    // A file that stands is answered `AlreadyExists` and kept, and a write that fails partway
    // leaves neither the target nor a temporary file, so a reader never meets a short file. Killed
    // by writing at the target's own name, by replacing a file that stands, and by a temporary
    // file left behind.
    #[rstest]
    #[case::a_file_stands(Some(&b"standing"[..]), <File as Write>::write_all)]
    #[case::the_write_fails(None, write_half_then_fail)]
    fn a_file_is_created_whole_or_not_at_all(
        #[case] standing: Option<&[u8]>,
        #[case] write: fn(&mut File, &[u8]) -> io::Result<()>,
    ) {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let target = scratch.path().join("target");
        if let Some(standing) = standing {
            fs::write(&target, standing).expect("the standing file is written");
        }

        let failure =
            create_file_atomically_through(&target, b"made", 0o600, LeftoverSweep::Swept, write)
                .expect_err("the create is refused");

        assert!(failure.removal_failure.is_none());
        assert_eq!(
            failure.failure.kind() == io::ErrorKind::AlreadyExists,
            standing.is_some(),
            "{failure}"
        );
        let entries: Vec<_> = fs::read_dir(scratch.path())
            .expect("the scratch folder lists")
            .map(|entry| entry.expect("an entry reads").file_name())
            .collect();
        assert_eq!(
            entries.len(),
            usize::from(standing.is_some()),
            "{entries:?}"
        );
        assert_eq!(fs::read(&target).ok().as_deref(), standing);
    }

    // A write holds its temporary file locked while it writes it only where a sweep covers the
    // folder, and makes the target either way. Killed by a write that locks where no sweep runs,
    // and by one that leaves the lock off where one does.
    #[rstest]
    #[case::swept(LeftoverSweep::Swept, true)]
    #[case::unswept(LeftoverSweep::Unswept, false)]
    fn a_write_holds_its_temporary_file_locked_only_where_a_sweep_runs(
        #[case] sweep: LeftoverSweep,
        #[case] is_locked: bool,
    ) {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let target = scratch.path().join("target");
        let mut was_locked = None;

        create_file_atomically_through(&target, b"made", 0o600, sweep, |file, contents| {
            let temporary = fs::read_dir(scratch.path())
                .expect("the scratch folder lists")
                .map(|entry| entry.expect("an entry reads").path())
                .find(|path| path != &target)
                .expect("the temporary file stands");
            let probe = File::open(temporary).expect("the temporary file opens");
            was_locked = Some(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
            file.write_all(contents)
        })
        .expect("the file is made");

        assert_eq!(was_locked, Some(is_locked));
        assert_eq!(fs::read(&target).expect("the target reads"), b"made");
    }

    // The temporary files a write to a target left are removed, and nothing else beside them: not
    // another target's, and not one a live write holds locked. Killed by a sweep that misses a
    // leftover, removes another file, or removes a held one.
    #[test]
    fn the_leftovers_of_a_write_are_removed_and_nothing_else() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        for name in [
            "target.key",
            "target.key.a1b2c3.tmp",
            "target.key.d4e5f6.tmp",
            "other.key.a1b2c3.tmp",
        ] {
            fs::write(scratch.path().join(name), b"bytes").expect("written");
        }
        let live_write = File::open(scratch.path().join("target.key.d4e5f6.tmp"))
            .expect("the live write's temporary file opens");
        live_write.lock().expect("the live write locks its file");

        let failures = remove_atomic_write_leftovers(scratch.path(), |name| name == "target.key");

        assert!(failures.is_empty(), "{failures:?}");

        let mut entries: Vec<_> = fs::read_dir(scratch.path())
            .expect("the scratch folder lists")
            .map(|entry| entry.expect("an entry reads").file_name())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            [
                "other.key.a1b2c3.tmp",
                "target.key",
                "target.key.d4e5f6.tmp"
            ]
        );
    }
}
