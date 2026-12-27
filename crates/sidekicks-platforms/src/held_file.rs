//! Keep the creating handle and parent through publication or cleanup. Where
//! a sweep can run, lock before writing and retry a lost name. Sweepers take
//! a conflicting lock and check the same entry before removing it.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::atomic_write::{TEMPORARY_RANDOM_LENGTH, TEMPORARY_SUFFIX};
use crate::entry_identity::{EntryIdentity, require_named_entry};
use crate::held_folder::check_child_name;
use crate::open_file_identity;
#[cfg(unix)]
use crate::posix::entry_identity::{is_marked_for_deletion, named_identity};
#[cfg(unix)]
use crate::posix::private_folder::verify_private_file as verify_temporary_access;
#[cfg(unix)]
use crate::posix::private_folder::{open_private_lock_file, verify_private_lock_file};
#[cfg(target_os = "windows")]
use crate::windows::entry_identity::{is_marked_for_deletion, named_identity};
#[cfg(target_os = "windows")]
use crate::windows::folder_security::FolderSecurity;
#[cfg(target_os = "windows")]
use crate::windows::private_folder::{open_private_lock_file, verify_private_lock_file};
use crate::{
    AtomicWriteError, DirectoryIdentity, FileFacts, HeldFolder, LeftoverSweep, RegularFileChange,
};

// A sweep can remove the writer's file between its creation and its lock.
const HELD_CREATE_ATTEMPTS: usize = 8;

/// An exclusive file lock in a private directory. Both handles stay open through the hold.
/// Dropping the value releases the lock before its directory.
#[derive(Debug)]
pub struct PrivateFileLock {
    _file: File,
    _parent: File,
}

/// A named temporary with its creating handle and original directory. Until
/// committed, a failed or abandoned operation removes only this selection.
#[derive(Debug)]
pub struct HeldTemporary {
    /// The creating handle used to fill the temporary.
    pub(crate) file: File,
    parent: HeldFolder,
    path: PathBuf,
    access: TemporaryAccess,
    sweep: LeftoverSweep,
    cleanup: Cleanup,
}

#[derive(Debug)]
enum Cleanup {
    Temporary,
    EmptyCopy {
        facts: Option<FileFacts>,
        #[cfg(unix)]
        destination: HeldFolder,
    },
    Keep,
}

/// Ordinary writes keep their creation mode. Private records require owner-only access.
#[derive(Clone, Copy, Debug)]
pub(crate) enum TemporaryAccess {
    /// Use the requested mode less the umask, inheriting permissions on Windows.
    Mode(u32),
    /// Create and verify a private record before writing any contents.
    Private,
    /// Create a private record among unrelated files. Its sweep can only
    /// recognize retirements that retain the exact target.
    #[cfg(target_os = "macos")]
    MixedPrivate,
}

/// Reserve directory stages separately from ordinary file temporaries.
pub(crate) const RETIREMENT_SUFFIX: &str = ".rtd";

/// The exact target of an atomic writer's direct child.
#[derive(Clone, Copy)]
pub(crate) enum AtomicLeftover<'a> {
    /// A locked or abandoned file.
    File(&'a str),
    /// A private directory used to retire an abandoned file.
    Retirement,
}

/// Shared sweeps can ignore an empty directory but must account for a
/// temporary file or retirement still held by a writer.
#[derive(PartialEq, Eq)]
pub(crate) enum LeftoverRemoval {
    /// This operation removed the entry.
    Removed,
    /// The entry disappeared, was busy, or its owner refused cleanup.
    Skipped,
    /// Only the exclusive owner may clean an empty retirement directory.
    #[cfg(unix)]
    UnclaimedEmpty,
}

impl<'a> AtomicLeftover<'a> {
    /// Select only a name the writer can mint for an admitted target.
    pub(crate) fn select(name: &'a str, is_target: impl Fn(&str) -> bool) -> Option<Self> {
        let (name, retirement) = if let Some(name) = name.strip_suffix(TEMPORARY_SUFFIX) {
            (name, false)
        } else if cfg!(unix) {
            (name.strip_suffix(RETIREMENT_SUFFIX)?, true)
        } else {
            return None;
        };
        let (target, random) = name.rsplit_once('.')?;
        if target.is_empty()
            || random.len() != TEMPORARY_RANDOM_LENGTH
            || !random.bytes().all(|byte| byte.is_ascii_alphanumeric())
            || !is_target(target)
        {
            return None;
        }
        Some(if retirement {
            Self::Retirement
        } else {
            Self::File(target)
        })
    }

    /// Whether this is a directory stage with an exact atomic target.
    #[cfg(unix)]
    pub(crate) fn is_retirement(name: &'a str) -> bool {
        matches!(Self::select(name, |_| true), Some(Self::Retirement))
    }
}

impl LeftoverSweep {
    /// Recognize an atomic file or retirement directory for an admitted
    /// target. Removal must still verify its type, identity and idle state.
    pub fn recognizes(name: &str, is_target: impl Fn(&str) -> bool) -> bool {
        AtomicLeftover::select(name, is_target).is_some()
    }
}

impl PrivateFileLock {
    /// Waits until the deadline or cancellation for a private lock on `path`. Fails if
    /// either the file or its parent is replaced or becomes unsafe while waiting, or on an
    /// I/O error. Blocking, for a caller already on the blocking pool.
    pub fn acquire(path: &Path, deadline: Instant, cancel: &CancellationToken) -> io::Result<Self> {
        const RETRY: Duration = Duration::from_millis(50);
        let remaining = || {
            if cancel.is_cancelled() {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
        };
        let parent_path = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        remaining()?;
        let (file, parent) = open_private_lock_file(path)?;
        loop {
            let wait = remaining()?;
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => std::thread::sleep(wait.min(RETRY)),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        remaining()?;
        verify_private_lock_file(&file, &parent)?;
        require_named_entry(parent_path, &parent)?;
        require_named_entry(path, &file)?;
        remaining()?;
        Ok(Self {
            _file: file,
            _parent: parent,
        })
    }
}

impl HeldTemporary {
    /// Start a locked copy. On POSIX a private stage protects the source of the
    /// rename. Windows pins the file itself against deletion and other writers.
    /// Refuse a collision, an unsuccessful lock or a displaced parent.
    pub fn create_copy(parent: &HeldFolder, folder: &Path) -> io::Result<Self> {
        let name = crate::regular_write::staging_name()?;
        let path = folder.join(&name);
        let access = TemporaryAccess::Mode(0o600);
        let destination = HeldFolder {
            folder: parent.folder.try_clone()?,
        };
        #[cfg(unix)]
        let (parent, file, path) = {
            use nix::fcntl::OFlag;
            use nix::sys::stat::Mode;

            let stage = parent.create_held_private_child(folder, name.as_ref())?;
            let contents = Path::new(crate::regular_write::STAGE_CONTENTS);
            let file = stage
                .lock_copy_stage(&path)
                .and_then(|()| {
                    stage.create_file(contents, OFlag::O_RDWR, Mode::S_IRUSR | Mode::S_IWUSR)
                })
                .map_err(
                    |failure| match stage.remove_copy_stage(&destination, &path) {
                        Ok(()) => failure,
                        Err(cleanup) => io::Error::other(AtomicWriteError {
                            failure,
                            removal_failure: Some(cleanup),
                        }),
                    },
                )?;
            (stage, file, path.join(contents))
        };
        #[cfg(target_os = "windows")]
        let (parent, file) = (
            destination,
            parent.create_temporary(folder, Path::new(&name), access, true)?,
        );
        // Even a failed first stat can leave a provably empty entry to retire.
        let facts = crate::file_facts_of(&file);
        let copy = Self {
            file,
            parent,
            path,
            access,
            sweep: LeftoverSweep::Swept,
            cleanup: Cleanup::EmptyCopy {
                facts: facts.as_ref().ok().copied(),
                #[cfg(unix)]
                destination,
            },
        };
        if let Err(failure) = facts
            .and_then(|_| copy.file.try_lock().map_err(io::Error::from))
            .and_then(|()| copy.verify())
        {
            return Err(io::Error::new(failure.kind(), copy.failed(failure)));
        }
        Ok(copy)
    }

    /// Transfer cleanup to the caller's receipt before writing any bytes.
    /// Refuse changes made while the reservation was being recorded.
    pub fn begin_copy(&mut self) -> io::Result<&File> {
        if !matches!(self.cleanup, Cleanup::EmptyCopy { .. }) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.verify()?;
        self.cleanup = Cleanup::Keep;
        Ok(&self.file)
    }

    /// The direct entry holding this copy, with its directory generation if
    /// the system uses a directory stage. Fail on a lost selection.
    pub fn copy_entry(&self) -> io::Result<(&Path, Option<DirectoryIdentity>)> {
        self.verify()?;
        #[cfg(unix)]
        {
            let identity = DirectoryIdentity::from_open_directory(&self.parent.folder)?;
            Ok((self.folder(), Some(identity)))
        }
        #[cfg(target_os = "windows")]
        Ok((self.path(), None))
    }

    /// Publish an exclusively created copy into the originally selected parent.
    /// Refuse a changed copy, a failed check, a lost name or a creation race.
    pub fn publish_copy_while(
        self,
        destination: &HeldFolder,
        target: &Path,
        ready: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        if !matches!(self.cleanup, Cleanup::Keep) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        check_child_name(target.as_os_str())?;
        let (entry, _) = self.copy_entry()?;
        let path = entry.parent().ok_or(io::ErrorKind::InvalidInput)?;
        destination.require_named_entry(path)?;
        #[cfg(unix)]
        {
            ready()?;
            self.verify()?;
            self.parent
                .publish_copy_payload(self.folder(), &self.file, destination, target)
        }
        #[cfg(target_os = "windows")]
        {
            let mut copy = self;
            copy.publish_new_while(target, ready)
        }
    }

    /// Create a locked private file under a fresh direct name. Fail on an
    /// occupied name, an unsafe directory, or repeated loss to the sweeper.
    pub fn create_private(
        parent: &HeldFolder,
        folder: &Path,
        mut fresh_name: impl FnMut() -> PathBuf,
    ) -> Result<Self, AtomicWriteError> {
        Self::create_with(
            parent,
            folder,
            TemporaryAccess::Private,
            LeftoverSweep::Swept,
            || {
                let name = fresh_name();
                let file =
                    parent.create_temporary(folder, &name, TemporaryAccess::Private, false)?;
                Ok((file, folder.join(name)))
            },
        )
    }

    /// Lock and check a new file before allowing a writer to use it. Retry
    /// only a lost name, never a changed parent or an unsafe file.
    pub(crate) fn create_with(
        parent: &HeldFolder,
        folder: &Path,
        access: TemporaryAccess,
        sweep: LeftoverSweep,
        mut create: impl FnMut() -> io::Result<(File, PathBuf)>,
    ) -> Result<Self, AtomicWriteError> {
        for _ in 0..HELD_CREATE_ATTEMPTS {
            let held = HeldFolder {
                folder: parent.folder.try_clone()?,
            };
            let (file, path) = create()?;
            let mut temporary = Self {
                file,
                path,
                parent: held,
                access,
                sweep,
                cleanup: Cleanup::Temporary,
            };
            let ready = (|| {
                if sweep == LeftoverSweep::Swept {
                    temporary.file.lock()?;
                }
                parent.require_named_entry(folder)?;
                if is_name_lost(&temporary.path, &temporary.file)? {
                    return Ok(false);
                }
                temporary.verify()?;
                Ok(true)
            })();
            match ready {
                Ok(true) => return Ok(temporary),
                Ok(false) => {
                    // A different entry at this name belongs to someone else.
                    temporary.cleanup = Cleanup::Keep;
                }
                Err(failure) => return Err(temporary.failed(failure)),
            }
        }
        Err(lost_names_failure().into())
    }

    /// The name last selected or published in the original folder.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The original handle, including the writer's lock.
    pub fn file(&self) -> &File {
        &self.file
    }

    /// Reject a displaced name or folder, an extra link or unsafe private access.
    pub fn verify(&self) -> io::Result<()> {
        self.verified_facts().map(|_| ())
    }

    fn verified_facts(&self) -> io::Result<FileFacts> {
        let folder = self.folder();
        self.parent.require_named_entry(folder)?;
        require_named_entry(&self.path, &self.file)?;
        let current = crate::file_facts_of(&self.file)?;
        if current.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Cleanup::EmptyCopy {
            facts,
            #[cfg(unix)]
            destination,
        } = &self.cleanup
        {
            if current.size != 0 || facts.is_some_and(|initial| current != initial) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            #[cfg(unix)]
            {
                destination
                    .require_named_entry(folder.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
                self.parent.verify_copy_stage(folder)?;
            }
        }
        if !matches!(self.access, TemporaryAccess::Mode(_)) {
            self.parent
                .verify_record_target(folder, self.name(), Some(&self.file))?;
            #[cfg(unix)]
            verify_temporary_access(&self.file)?;
            #[cfg(target_os = "windows")]
            FolderSecurity::check_private_file(&self.file)?;
        }
        Ok(current)
    }

    /// Move to a fresh direct name. Retain ownership for rollback until
    /// committed. Fail on a collision, lost selection, refusal or rename error.
    pub fn publish_new_while(
        &mut self,
        name: &Path,
        ready: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.publish(name, || {
            ready()?;
            Ok(RegularFileChange::Create)
        })
        .map(|_| ())
    }

    /// Release the writer lock after publication. Closing the handle also
    /// releases it, but Windows readers may otherwise have to wait.
    pub fn keep(mut self) {
        self.cleanup = Cleanup::Keep;
        if self.sweep == LeftoverSweep::Swept
            && let Err(error) = self.file.unlock()
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a published file could not be unlocked"
            );
        }
    }

    /// Remove the selected entry if still named here. Leave any replacement
    /// alone. Fail on a displaced folder or removal error, without retrying on drop.
    pub fn discard(mut self) -> io::Result<()> {
        let result = self.remove();
        self.cleanup = Cleanup::Keep;
        result
    }

    /// Complete an individual write. Retire an unused temporary on skip
    /// or failure, preserving any cleanup error beside the original.
    pub(crate) fn finish(
        mut self,
        target: &Path,
        check: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> Result<bool, AtomicWriteError> {
        let name = Path::new(target.file_name().expect("a staged target has a name"));
        let written = self.publish(name, check);
        if matches!(written, Ok(true)) {
            self.keep();
            return Ok(true);
        }
        crate::regular_write::finish_regular_write(written, || self.discard())
    }

    fn publish(
        &mut self,
        name: &Path,
        ready: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> io::Result<bool> {
        check_child_name(name.as_os_str())?;
        let written =
            self.parent
                .publish_temporary(self.folder(), self.name(), &self.file, name, || {
                    let change = ready()?;
                    self.verify()?;
                    Ok(change)
                })?;
        if written {
            self.path.set_file_name(name);
        }
        Ok(written)
    }

    /// Keep a failed cleanup beside the error that ended the write.
    pub(crate) fn failed(self, failure: io::Error) -> AtomicWriteError {
        AtomicWriteError {
            failure,
            removal_failure: self.discard().err(),
        }
    }

    fn folder(&self) -> &Path {
        self.path.parent().expect("a temporary file has a parent")
    }

    fn name(&self) -> &Path {
        Path::new(
            self.path
                .file_name()
                .expect("a temporary has a direct name"),
        )
    }

    fn remove(&self) -> io::Result<()> {
        #[cfg(unix)]
        if let Cleanup::EmptyCopy { destination, .. } = &self.cleanup {
            let facts = self.verified_facts()?;
            self.parent.retire_copy_payload(
                destination,
                self.folder(),
                self.name(),
                &self.file,
                facts,
            )?;
            return self.parent.remove_copy_stage(destination, self.folder());
        }
        #[cfg(target_os = "windows")]
        if matches!(self.cleanup, Cleanup::EmptyCopy { .. }) {
            self.verify()?;
        }
        self.parent.require_named_entry(self.folder())?;
        if is_name_lost(&self.path, &self.file)? {
            return self.parent.require_named_entry(self.folder());
        }
        // A refused permission check can itself have ended the write. Require
        // identity and isolation for cleanup without accepting the file as private.
        if crate::file_facts_of(&self.file)?.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.parent
            .discard_temporary(self.folder(), self.name(), &self.file, self.access)
    }
}

impl Drop for HeldTemporary {
    fn drop(&mut self) {
        if !matches!(self.cleanup, Cleanup::Keep)
            && let Err(error) = self.remove()
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "an abandoned temporary file could not be removed"
            );
        }
    }
}

impl HeldFolder {
    /// Reclaim an interrupted copy only through its recorded stage and a
    /// final check of the actual idle file. Refuse a changed or busy selection.
    pub fn retire_copy_while(
        &self,
        folder: &Path,
        name: &Path,
        directory: Option<DirectoryIdentity>,
        check: impl FnOnce(&File, FileFacts) -> io::Result<()>,
    ) -> io::Result<()> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(folder)?;
        #[cfg(unix)]
        {
            let original = directory
                .filter(|id| !id.is_ambiguous())
                .ok_or(io::ErrorKind::InvalidData)?;
            let path = folder.join(name);
            let held = Self::open_stored(folder, &path)?;
            held.require_identity(&path, original)?;
            held.lock_copy_stage(&path)?;
            if let Some((child, file, facts)) = held.copy_payload(&path)? {
                file.try_lock_shared().map_err(io::Error::from)?;
                check(&file, facts)?;
                held.retire_copy_payload(self, &path, &child, &file, facts)?;
            }
            held.remove_copy_stage(self, &path)?;
        }
        #[cfg(target_os = "windows")]
        {
            if directory.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some((file, facts)) = self.open_isolated_file(folder, name)? {
                file.try_lock_shared().map_err(io::Error::from)?;
                if !self.remove_regular_file_while(folder, name, &file, || {
                    check(&file, facts)?;
                    self.require_named_entry(folder)?;
                    Ok(crate::file_facts_of(&file)? == facts)
                })? {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
        }
        self.flush(folder)
    }

    /// Create only a direct child. Refuse an unsafe private parent before
    /// opening even an empty file, and an occupied name for either mode.
    pub(crate) fn create_temporary(
        &self,
        folder: &Path,
        name: &Path,
        access: TemporaryAccess,
        flush: bool,
    ) -> io::Result<File> {
        check_child_name(name.as_os_str())?;
        if !matches!(access, TemporaryAccess::Mode(_)) {
            self.verify_record_target(folder, name, None)?;
        }
        self.create_temporary_child(folder, name, access, flush)
    }

    /// Remove a selected single-name file whose writer sweeps this exact target.
    /// Keep any interrupted retirement in the same target's namespace. Return
    /// false if the final check declines, and fail on a changed entry or parent.
    pub fn remove_swept_file_while(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        check: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let approved = || {
            if !check()? {
                return Ok(false);
            }
            if crate::file_facts_of(file)?.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(true)
        };
        #[cfg(unix)]
        {
            check_child_name(name.as_os_str())?;
            let target = name.to_str().ok_or(io::ErrorKind::InvalidInput)?;
            if !file.metadata()?.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.retire_atomic_file_while(folder, name, file, target, approved)
        }
        #[cfg(target_os = "windows")]
        self.remove_regular_file_while(folder, name, file, approved)
    }

    /// Remove one idle temporary under the owner's exclusive claim. The
    /// check must confirm that claim, including for an empty retirement
    /// directory. Return false when skipped and fail on unsafe selections.
    pub fn remove_atomic_leftover_while(
        &self,
        folder: &Path,
        name: &Path,
        is_target: impl Fn(&str) -> bool,
        check: impl Fn() -> io::Result<bool>,
    ) -> io::Result<bool> {
        let selected = name
            .to_str()
            .and_then(|name| AtomicLeftover::select(name, is_target))
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(
            self.remove_atomic_leftover(folder, name, selected, Some(&check))?
                == LeftoverRemoval::Removed,
        )
    }

    /// Keep the selection through the lock and the last mutation. Without
    /// exclusive ownership, a directory must contain the retirement proof.
    pub(crate) fn remove_atomic_leftover(
        &self,
        folder: &Path,
        name: &Path,
        selected: AtomicLeftover<'_>,
        exclusive: Option<&dyn Fn() -> io::Result<bool>>,
    ) -> io::Result<LeftoverRemoval> {
        check_child_name(name.as_os_str())?;
        self.require_named_entry(folder)?;
        let remove = || {
            let entry = crate::entry_identity(&folder.join(name))?;
            let _target = match selected {
                AtomicLeftover::File(target) if !entry.is_folder => target,
                #[cfg(unix)]
                AtomicLeftover::Retirement if entry.is_folder => {
                    return crate::posix::file_system::private_stage::remove_atomic_retirement(
                        self,
                        folder,
                        name,
                        entry.identity,
                        exclusive,
                    );
                }
                _ => return Err(io::ErrorKind::InvalidData.into()),
            };
            let Some((file, facts)) = self.open_isolated_file(folder, name)? else {
                return Ok(LeftoverRemoval::Skipped);
            };
            if entry.identity != facts.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // An exclusive writer cannot acquire the lock until this
            // handle closes, even if the writer just created this file.
            match file.try_lock_shared() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(LeftoverRemoval::Skipped),
                Err(TryLockError::Error(error)) => return Err(error),
            }
            let approved = || {
                Ok(exclusive.map_or(Ok(true), |check| check())?
                    && crate::file_facts_of(&file)? == facts)
            };
            #[cfg(unix)]
            let removed = self.retire_atomic_file_while(folder, name, &file, _target, approved)?;
            #[cfg(target_os = "windows")]
            let removed = self.remove_regular_file_while(folder, name, &file, approved)?;
            Ok(if removed {
                LeftoverRemoval::Removed
            } else {
                LeftoverRemoval::Skipped
            })
        };
        let removed = match remove() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Missing authority or a failed callback is not evidence
                // that the selected temporary was removed elsewhere.
                match crate::entry_identity(&folder.join(name)) {
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
                        LeftoverRemoval::Skipped
                    }
                    _ => return Err(error),
                }
            }
            Err(error) if crate::is_resource_busy(&error) => LeftoverRemoval::Skipped,
            result => result?,
        };
        self.require_named_entry(folder)?;
        Ok(removed)
    }
}

/// Whether another handle holds the file at `path` locked, as a writer holds one it is writing; a
/// file already gone is not held. Opens the file read-only and probes with a shared lock released
/// at once, so the probe never keeps a later read of the file waiting and never needs write access
/// to it. Fails with the open's or the lock's error.
pub fn is_held(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(failure) => return Err(failure),
    };
    match file.try_lock_shared() {
        Ok(()) => {
            file.unlock()?;
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(failure)) => Err(failure),
    }
}

// Whether the name `path` no longer names the open file `file`, as a sweep that removed it leaves
// it: nothing is there, another entry is, or the name is refused while `file` is marked for
// deletion, as Windows refuses a removed name another handle still holds. Fails with any other
// error reading the name or the file, a refusal of a file not so marked among them.
fn is_name_lost(path: &Path, file: &File) -> io::Result<bool> {
    is_named_identity_lost(named_identity(path), open_file_identity(file)?, || {
        is_marked_for_deletion(file)
    })
}

// `is_name_lost` on the identity the name read, `named`, the held file's, `held`, and the held
// file's mark for deletion, read only for a refused name.
fn is_named_identity_lost(
    named: io::Result<EntryIdentity>,
    held: EntryIdentity,
    is_marked: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    match named {
        Ok(named) => Ok(named != held),
        Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(refused) if refused.kind() == io::ErrorKind::PermissionDenied => {
            if is_marked()? {
                Ok(true)
            } else {
                Err(refused)
            }
        }
        Err(failure) => Err(failure),
    }
}

fn lost_names_failure() -> io::Error {
    io::Error::other("every name the file was made under was removed before it was locked")
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File, TryLockError};
    use std::io;

    use rstest::rstest;

    use super::{HELD_CREATE_ATTEMPTS, HeldTemporary, TemporaryAccess, is_named_identity_lost};
    use crate::entry_identity::EntryIdentity;
    use crate::{HeldFolder, LeftoverSweep, create_new_file, entry_identity, open_file_identity};

    const HELD: EntryIdentity = EntryIdentity { volume: 1, file: 7 };

    // A sweep that removes a file in the instant between its create and its lock costs that try its
    // name: the create tries a fresh one and answers a file its name still names, held locked, or
    // fails once every try lost, leaving no file. Killed by a lost name answered as kept, by the
    // retry dropped and by the bound removed.
    #[rstest]
    #[case::lost_once(1)]
    #[case::lost_every_time(HELD_CREATE_ATTEMPTS)]
    fn a_held_create_tries_a_fresh_name_when_a_sweep_took_one(#[case] lost: usize) {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let name = |call: usize| scratch.path().join(format!("held-{call}"));
        let mut calls = 0;

        let parent = HeldFolder::open(scratch.path()).expect("the folder opens");
        let made = HeldTemporary::create_with(
            &parent,
            scratch.path(),
            TemporaryAccess::Mode(0o600),
            LeftoverSweep::Swept,
            || {
                if calls == HELD_CREATE_ATTEMPTS {
                    return Err(io::Error::other("a create past the bound"));
                }
                let path = name(calls);
                calls += 1;
                let file = create_new_file(&path, 0o600)?;
                if calls <= lost {
                    // The sweep wins the window: the file is not yet locked, so it goes.
                    fs::remove_file(&path)?;
                }
                Ok((file, path))
            },
        );

        let left: Vec<_> = fs::read_dir(scratch.path())
            .expect("the scratch folder lists")
            .map(|entry| entry.expect("an entry reads").path())
            .collect();
        if lost < HELD_CREATE_ATTEMPTS {
            let made = made.expect("a fresh name is kept");
            let path = made.path();
            let file = made.file();
            assert_eq!(calls, lost + 1);
            assert_eq!(path, name(lost));
            assert_eq!(left, [name(lost)]);
            assert_eq!(
                entry_identity(path).expect("the name reads").identity,
                open_file_identity(file).expect("the file reads")
            );
            let probe = File::open(path).expect("the made file opens");
            assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
            made.keep();
        } else {
            let failure = made.expect_err("every name was lost");
            assert!(failure.removal_failure.is_none(), "{failure}");
            assert_eq!(failure.failure.kind(), io::ErrorKind::Other);
            assert!(
                failure.failure.to_string().starts_with("every name"),
                "{failure}"
            );
            assert!(left.is_empty(), "{left:?}");
            assert_eq!(calls, HELD_CREATE_ATTEMPTS);
        }
    }

    // A name is lost when nothing or another entry is there, or when it is refused while the held
    // file is marked for deletion; a refusal of an unmarked file is a real one and is answered, as
    // is any other failure, and the name of the held file itself is kept. Killed by the mark's
    // test dropped, so every refusal reads as lost, and by a check that answers "still named".
    #[rstest]
    #[case::still_named(Ok(HELD), false, Some(false))]
    #[case::another_entry(Ok(EntryIdentity { volume: 1, file: 8 }), false, Some(true))]
    #[case::gone(Err(io::ErrorKind::NotFound), false, Some(true))]
    #[case::refused_while_marked(Err(io::ErrorKind::PermissionDenied), true, Some(true))]
    #[case::refused_unmarked(Err(io::ErrorKind::PermissionDenied), false, None)]
    #[case::other_failure(Err(io::ErrorKind::Interrupted), true, None)]
    fn a_name_is_lost_only_when_a_sweep_took_it(
        #[case] named: Result<EntryIdentity, io::ErrorKind>,
        #[case] is_marked: bool,
        #[case] expected: Option<bool>,
    ) {
        let named = named.map_err(io::Error::from);
        let kind = named.as_ref().err().map(io::Error::kind);

        let answer = is_named_identity_lost(named, HELD, || Ok(is_marked));

        match expected {
            Some(is_lost) => assert_eq!(answer.expect("the check answers"), is_lost),
            None => assert_eq!(
                answer.expect_err("the failure is answered").kind(),
                kind.unwrap()
            ),
        }
    }
}
