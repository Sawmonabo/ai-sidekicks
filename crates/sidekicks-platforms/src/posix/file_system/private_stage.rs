//! A swept write locks its staging directory before creating the payload.
//! Only a locked directory with that payload alone can be swept after interruption.

use std::fs::{File, TryLockError};
use std::io;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fstatat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use sha2::{Digest as _, Sha256};

use super::{
    MountPolicy, StagingFolder, entry_names, open_in_folder, open_tree_folder, rename_exclusive,
    require_entry, unlink_entry,
};
use crate::held_file::{AtomicLeftover, LeftoverRemoval};
use crate::posix::private_folder::{
    verify_owned_file, verify_private_file, verify_private_parent, verify_record_access,
};
use crate::regular_write::{StageCheck, StageSelection, WritePermissions, staging_name};
use crate::{
    AtomicWriteError, ConditionalWrite, EntryIdentity, FileFacts, HeldFolder, RegularFileOpen,
    ReplacementMode,
};

pub(super) use crate::regular_write::STAGE_CONTENTS as CONTENTS;

const RETIRED_PREFIX: &str = "retired-";

struct Payload {
    // Darwin cannot open a mode-000 file without read authority. For that
    // reservation use no-follow metadata relative to the selected directory.
    file: Option<File>,
    facts: FileFacts,
    changed_at: SystemTime,
    name: PathBuf,
}

impl<'a> StagingFolder<'a> {
    pub(super) fn for_write(
        parent: &'a File,
        permissions: WritePermissions<'_>,
        name: &Path,
    ) -> io::Result<Self> {
        let stage = Self::create(parent, permissions.stage_name(name)?)?;
        if permissions.is_private_stage()
            || matches!(
                permissions,
                WritePermissions::Regular(ReplacementMode::CreateSwept(_))
            )
        {
            stage.folder.try_lock()?;
            require_entry(parent, &stage.name, &stage.folder)?;
        }
        Ok(stage)
    }

    /// Create the payload under this stage, retaining a readable handle for
    /// private copies. The copy owner selects when byte fallback is allowed.
    pub(super) fn create_payload(
        &self,
        permissions: WritePermissions<'_>,
        mode: ReplacementMode,
    ) -> Result<File, AtomicWriteError> {
        // The new owner must be able to reopen the clone before protecting
        // it. A source readable only through other grants needs a byte copy.
        #[cfg(target_os = "macos")]
        if let WritePermissions::Clone(source, cloned, access) = permissions
            && crate::file_mode_of(source)? & 0o400 != 0
        {
            let name = Path::new(CONTENTS);
            match crate::macos::volume::clone_child(source, &self.folder, name) {
                Ok(()) => {
                    // The clone was created atomically. Without a selected
                    // handle we cannot unlink by name, even in private staging.
                    let file = open_in_folder(&self.folder, name, MountPolicy::StayOnMount)
                        .and_then(|entry| match entry {
                            RegularFileOpen::Opened(file) => Ok(file),
                            RegularFileOpen::Gone
                            | RegularFileOpen::Link
                            | RegularFileOpen::SpecialFile => {
                                Err(io::ErrorKind::InvalidData.into())
                            }
                        })
                        .map_err(|failure| AtomicWriteError {
                            failure,
                            removal_failure: Some(io::Error::other(
                                "the staged clone could not be identified for removal",
                            )),
                        })?;
                    cloned.set(true);
                    return Ok(file);
                }
                Err(error) => {
                    access.check_clone_failure(source, name, error)?;
                }
            }
        }
        let access = if permissions.is_private_stage() {
            OFlag::O_RDWR
        } else {
            OFlag::O_WRONLY
        };
        let flags = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC | access;
        let initial_mode = match mode {
            ReplacementMode::Exact(_) => Mode::S_IRUSR | Mode::S_IWUSR,
            ReplacementMode::Create(bits) | ReplacementMode::CreateSwept(bits) => {
                Mode::from_bits_truncate(bits)
            }
        };
        Ok(File::from(
            openat(&self.folder, CONTENTS, flags, initial_mode).map_err(io::Error::from)?,
        ))
    }

    /// A clone starts with the source mode. Protect the selected single-link
    /// file while the private stage still shields it from other users.
    #[cfg(target_os = "macos")]
    pub(super) fn protect_clone(&self, file: &File) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        require_entry(&self.folder, CONTENTS, file)?;
        verify_owned_file(file)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    }

    /// Claim the name before unlinking. Fail on a changed entry or a failed
    /// removal, attempting to restore a displaced entry to its original name.
    pub(super) fn retire(
        &self,
        name: &Path,
        file: &File,
        facts: Option<FileFacts>,
    ) -> io::Result<()> {
        self.retire_checked(name, facts, |parent, entry, moved| {
            require_entry(parent, entry, file)?;
            if let Some(expected) = facts {
                verify_facts(expected, crate::file_facts_of(file)?, moved)?;
            }
            Ok(())
        })
    }

    fn retire_checked(
        &self,
        name: &Path,
        facts: Option<FileFacts>,
        verify: impl Fn(&File, &Path, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let flags = if facts.is_some() {
            UnlinkatFlags::NoRemoveDir
        } else {
            UnlinkatFlags::RemoveDir
        };
        // Without a lock a sweeper cannot safely claim this retirement.
        // Preserve ordinary removal on systems that lack directory locks.
        let retirement = match facts {
            // Atomic retirement already holds the lock before admission.
            Some(facts)
                if AtomicLeftover::is_retirement(&self.name) || self.folder.try_lock().is_ok() =>
            {
                retired_name(self.parent, &self.folder, &self.name, &facts)?
            }
            _ => "retired".to_owned(),
        };
        let retired = Path::new(&retirement);
        verify_private_parent(&self.folder)?;
        require_entry(self.parent, &self.name, &self.folder)?;
        claim_and_remove(self.parent, name, &self.folder, retired, flags, verify)
    }
}

// Recheck the claimed entry after the move. On failure the original name
// can be restored only if no other entry now occupies it.
fn claim_and_remove(
    parent: &File,
    name: &Path,
    folder: &File,
    retired: &Path,
    flags: UnlinkatFlags,
    verify: impl Fn(&File, &Path, bool) -> io::Result<()>,
) -> io::Result<()> {
    verify(parent, name, false)?;
    rename_exclusive(parent.as_raw_fd(), name, folder.as_raw_fd(), retired)?;
    let removed = verify(folder, retired, true)
        .and_then(|()| unlinkat(folder, retired, flags).map_err(io::Error::from));
    if removed.is_err()
        && let Err(error) = rename_exclusive(folder.as_raw_fd(), retired, parent.as_raw_fd(), name)
    {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "an entry could not be restored from its private staging directory"
        );
    }
    removed
}

impl HeldFolder {
    /// Reserve a recoverable name in the same directory without adding a
    /// child stage that can outlive removal of its last file. Require the
    /// account to own the directory and exclude other writers. The name
    /// alone is never proof of the file's identity.
    pub(crate) fn final_claim(&self, facts: FileFacts) -> io::Result<PathBuf> {
        verify_record_access(&self.folder)?;
        Ok(PathBuf::from(retired_name(
            &self.folder,
            &self.folder,
            "",
            &facts,
        )?))
    }

    /// Reuse the exclusive rename and post-claim check. A retry after
    /// rename already holds the exact claim, so no second stage is needed.
    pub(crate) fn finish_claim(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        facts: FileFacts,
    ) -> io::Result<()> {
        let claim = self.final_claim(facts)?;
        let verify = |parent: &File, entry: &Path, moved| {
            self.require_named_entry(folder)?;
            verify_record_access(parent)?;
            require_entry(parent, entry, file)?;
            verify_facts(facts, crate::file_facts_of(file)?, moved)
        };
        let flags = UnlinkatFlags::NoRemoveDir;
        if name == claim {
            verify(&self.folder, name, false)?;
            unlink_entry(&self.folder, name, file, flags)
        } else {
            claim_and_remove(&self.folder, name, &self.folder, &claim, flags, verify)
        }
    }

    /// The parent must exclude other writers. The final descriptor-relative
    /// rmdir refuses new contents without leaving a second child on disk.
    pub(crate) fn unlink_empty_child(
        &self,
        name: &std::ffi::OsStr,
        child: &Self,
    ) -> io::Result<()> {
        verify_record_access(&self.folder)?;
        unlink_entry(&self.folder, name, &child.folder, UnlinkatFlags::RemoveDir)
    }

    /// Dispose of an empty locked copy stage through its original parent.
    /// Fail if it moved, lost privacy or gained any child.
    pub(crate) fn remove_empty_copy_stage(
        &self,
        destination: &Self,
        path: &Path,
    ) -> io::Result<()> {
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        destination.require_named_entry(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        self.verify_copy_stage(path)?;
        if !is_empty(&self.folder)? {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        unlink_entry(
            &destination.folder,
            name,
            &self.folder,
            UnlinkatFlags::RemoveDir,
        )
    }

    /// Open only the sole payload of a locked copy stage. A prior retirement
    /// may have moved it already. Refuse unrecognized or additional children.
    pub(crate) fn copy_payload(
        &self,
        path: &Path,
    ) -> io::Result<Option<(PathBuf, File, FileFacts)>> {
        if is_empty(&self.folder)? {
            return Ok(None);
        }
        let name = sole_entry(&self.folder)?.ok_or(io::ErrorKind::InvalidData)?;
        if name != Path::new(CONTENTS)
            && !name.to_str().is_some_and(|s| s.starts_with(RETIRED_PREFIX))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (file, facts) = self
            .open_isolated_file(path, &name)?
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(Some((name, file, facts)))
    }

    /// Claim the payload inside its own locked private stage so the recorded
    /// parent and stage still locate it after a stop between rename and unlink.
    pub(crate) fn retire_copy_payload(
        &self,
        destination: &Self,
        path: &Path,
        name: &Path,
        file: &File,
        facts: FileFacts,
    ) -> io::Result<()> {
        let stage = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(io::ErrorKind::InvalidInput)?;
        let marker = retired_name(&destination.folder, &self.folder, stage, &facts)?;
        let retired = Path::new(&marker);
        let verify = |folder: &File, entry: &Path, moved| {
            destination.require_named_entry(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
            require_entry(&destination.folder, stage, folder)?;
            verify_private_parent(folder)?;
            verify_owned_file(file)?;
            if sole_entry(folder)?.as_deref() != Some(entry) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            require_entry(folder, entry, file)?;
            verify_facts(facts, crate::file_facts_of(file)?, moved)
        };
        let flags = UnlinkatFlags::NoRemoveDir;
        if name == retired {
            verify(&self.folder, name, false)?;
            unlink_entry(&self.folder, name, file, flags)
        } else if name == Path::new(CONTENTS) {
            claim_and_remove(&self.folder, name, &self.folder, retired, flags, verify)
        } else {
            Err(io::ErrorKind::InvalidData.into())
        }
    }

    /// Read a socket in this private directory, refusing links, another owner,
    /// a mount crossing or a changed directory.
    pub fn socket_facts(&self, folder: &Path, name: &Path) -> io::Result<FileFacts> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        self.require_named_entry(folder)?;
        verify_private_parent(&self.folder)?;
        let facts = special_facts_at(&self.folder, name, libc::S_IFSOCK)?;
        self.require_named_entry(folder)?;
        Ok(facts)
    }

    /// Claim only the selected socket after rechecking its authorization.
    /// Restore a displaced entry when possible and fail on any change.
    pub fn remove_selected_socket(
        &self,
        folder: &Path,
        name: &Path,
        expected: FileFacts,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        verify_facts(expected, self.socket_facts(folder, name)?, false)?;
        let stage = StagingFolder::create(&self.folder, staging_name()?)?;
        check()?;
        stage.retire_checked(name, Some(expected), |parent, entry, moved| {
            self.require_named_entry(folder)?;
            verify_private_parent(&self.folder)?;
            verify_facts(
                expected,
                special_facts_at(parent, entry, libc::S_IFSOCK)?,
                moved,
            )
        })
    }

    /// Claim a selected symbolic link without following it. Fail on a changed
    /// name or type, restoring an unexpected entry when the name is still free.
    pub fn remove_selected_link(
        &self,
        folder: &Path,
        name: &Path,
        identity: EntryIdentity,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        self.require_named_entry(folder)?;
        let expected = special_facts_at(&self.folder, name, libc::S_IFLNK)?;
        if expected.identity != identity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let stage = StagingFolder::create(&self.folder, staging_name()?)?;
        check()?;
        stage.retire_checked(name, Some(expected), |parent, entry, moved| {
            self.require_named_entry(folder)?;
            verify_facts(
                expected,
                special_facts_at(parent, entry, libc::S_IFLNK)?,
                moved,
            )
        })
    }
}

fn special_facts_at(parent: &File, name: &Path, kind: libc::mode_t) -> io::Result<FileFacts> {
    use crate::posix::file_facts::nanoseconds;

    let entry = fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if entry.st_mode & libc::S_IFMT != kind
        || entry.st_uid != nix::unistd::getuid().as_raw()
        || entry.st_nlink != 1
        || entry.st_dev != nix::sys::stat::fstat(parent)?.st_dev
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(FileFacts {
        identity: EntryIdentity {
            volume: crate::open_file_identity(parent)?.volume,
            file: u128::from(entry.st_ino),
        },
        size: u64::try_from(entry.st_size).map_err(io::Error::other)?,
        link_count: 1,
        modified: nanoseconds(entry.st_mtime, entry.st_mtime_nsec),
        changed: nanoseconds(entry.st_ctime, entry.st_ctime_nsec),
    })
}

impl WritePermissions<'_> {
    fn is_private_stage(self) -> bool {
        match self {
            Self::Conditional(
                ConditionalWrite::Private(_) | ConditionalWrite::CreatePrivateRecord,
                _,
            ) => true,
            #[cfg(target_os = "macos")]
            Self::Clone(_, _, crate::CopyAccess::Private { .. }) => true,
            _ => false,
        }
    }

    pub(super) fn verify_payload_access(self, file: &File) -> io::Result<()> {
        if self.is_private_stage() || matches!(self, Self::RunFile(_)) {
            verify_private_file(file)?;
        }
        Ok(())
    }
}

impl Payload {
    fn from_open(file: File, name: &Path) -> io::Result<Self> {
        let facts = crate::file_facts_of(&file)?;
        let changed_at = crate::entry_changed_at(&file.metadata()?)?;
        Ok(Self {
            file: Some(file),
            name: name.to_owned(),
            facts,
            changed_at,
        })
    }

    fn empty(parent: &File, name: &Path) -> io::Result<Option<Self>> {
        let entry = fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
        if entry.st_mode != libc::S_IFREG
            || entry.st_size != 0
            || entry.st_nlink != 1
            || entry.st_uid != nix::unistd::getuid().as_raw()
        {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        {
            let file = File::from(super::open_through_no_link(
                parent,
                name,
                OFlag::O_PATH | OFlag::O_CLOEXEC,
                MountPolicy::StayOnMount,
            )?);
            verify_private_file(&file)?;
            let held = nix::sys::stat::fstat(&file)?;
            if held.st_dev != entry.st_dev
                || held.st_ino != entry.st_ino
                || held.st_mode != libc::S_IFREG
                || held.st_size != 0
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            require_entry(parent, name, &file)?;
            Self::from_open(file, name).map(Some)
        }
        #[cfg(target_os = "macos")]
        {
            use crate::posix::file_facts::{nanoseconds, system_time};

            let directory = nix::sys::stat::fstat(parent)?;
            if entry.st_dev != directory.st_dev {
                return Err(io::ErrorKind::CrossesDevices.into());
            }
            let facts = FileFacts {
                identity: EntryIdentity {
                    volume: crate::open_file_identity(parent)?.volume,
                    file: u128::from(entry.st_ino),
                },
                size: 0,
                link_count: 1,
                modified: nanoseconds(entry.st_mtime, entry.st_mtime_nsec),
                changed: nanoseconds(entry.st_ctime, entry.st_ctime_nsec),
            };
            let changed_at = system_time(entry.st_mtime, entry.st_mtime_nsec)
                .max(system_time(entry.st_ctime, entry.st_ctime_nsec));
            Ok(Some(Self {
                file: None,
                facts,
                name: name.to_owned(),
                changed_at,
            }))
        }
    }

    fn verify_empty(&self, parent: &File, name: &Path, moved: bool) -> io::Result<()> {
        let current = Self::empty(parent, name)?.ok_or(io::ErrorKind::InvalidData)?;
        verify_facts(self.facts, current.facts, moved)
    }
}

// Moving the selected entry into the private directory may change ctime alone.
fn verify_facts(mut expected: FileFacts, current: FileFacts, moved: bool) -> io::Result<()> {
    if moved {
        expected.changed = current.changed;
    }
    if current != expected {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// List or retire an exact empty reservation, bound to its original parent.
/// Fail if it changed before the private move or if a metadata check failed.
pub(crate) fn empty_temporary(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    remove: Option<StageCheck<'_>>,
) -> io::Result<Option<(EntryIdentity, SystemTime)>> {
    let Some(selected) = Payload::empty(&parent.folder, name)? else {
        return Ok(None);
    };
    parent.verify_record_target(root, name, None)?;
    let listed = (selected.facts.identity, selected.changed_at);
    if let Some(check) = remove {
        let stage = StagingFolder::create(&parent.folder, staging_name()?)?;
        if !check(listed.0, listed.1)? {
            return Ok(None);
        }
        parent.verify_record_target(root, name, None)?;
        stage.retire_checked(name, Some(selected.facts), |folder, name, moved| {
            selected.verify_empty(folder, name, moved)
        })?;
    }
    Ok(Some(listed))
}

/// Identify the sole payload for an age check. Ignore incomplete stages
/// and refuse displaced directories or an unsafe file.
pub(crate) fn open_stage(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    selection: StageSelection<'_>,
) -> io::Result<Option<(EntryIdentity, SystemTime)>> {
    let stage = open_tree_folder(&parent.folder, name)?;
    let selected = select_payload(&parent.folder, &stage, name, selection)?;
    parent.require_named_entry(root)?;
    require_entry(&parent.folder, name, &stage)?;
    Ok(selected.map(|payload| (payload.facts.identity, payload.changed_at)))
}

/// A shared sweep needs a recognized payload. An exclusive owner can
/// also reclaim an empty reservation after verifying its original claim.
/// Refuse changed, unsafe or unrecognized contents.
pub(crate) fn remove_atomic_retirement(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    identity: EntryIdentity,
    exclusive: Option<&dyn Fn() -> io::Result<bool>>,
) -> io::Result<LeftoverRemoval> {
    let stage = open_tree_folder(&parent.folder, name)?;
    if crate::open_file_identity(&stage)? != identity {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let selection = StageSelection::Retirements;
    if !is_empty(&stage)? {
        let payload = select_payload(&parent.folder, &stage, name, selection)?
            .ok_or(io::ErrorKind::InvalidData)?;
        let removed = remove_payload(parent, root, name, stage, payload, selection, &|_, _| {
            exclusive.map_or(Ok(true), |check| check())
        })?;
        return Ok(if removed {
            LeftoverRemoval::Removed
        } else {
            LeftoverRemoval::Skipped
        });
    }

    // Between mkdir and the lock, or after unlink and before rmdir,
    // there is no payload from which to prove a retirement. Never infer
    // emptiness from sole_entry, which also rejects multiple children.
    require_entry(&parent.folder, name, &stage)?;
    let Some(check) = exclusive else {
        return Ok(LeftoverRemoval::UnclaimedEmpty);
    };
    verify_private_parent(&stage)?;
    match stage.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(LeftoverRemoval::Skipped),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    if !check()? {
        return Ok(LeftoverRemoval::Skipped);
    }
    parent.verify_record_target(root, name, None)?;
    verify_private_parent(&stage)?;
    if !is_empty(&stage)? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    unlink_entry(&parent.folder, name, &stage, UnlinkatFlags::RemoveDir)?;
    Ok(LeftoverRemoval::Removed)
}

fn is_empty(stage: &File) -> io::Result<bool> {
    let mut names = entry_names(open_tree_folder(stage, Path::new("."))?)?;
    Ok(names.next().transpose()?.is_none())
}

/// Remove only the selected private file under the stage lock. A live
/// writer or an unrecognized entry stays. Fail on unsafe access or I/O errors.
pub(crate) fn remove_idle_stage(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    selection: StageSelection<'_>,
    check: StageCheck<'_>,
) -> io::Result<bool> {
    let stage = open_tree_folder(&parent.folder, name)?;
    let Some(payload) = select_payload(&parent.folder, &stage, name, selection)? else {
        return Ok(false);
    };
    remove_payload(parent, root, name, stage, payload, selection, check)
}

fn remove_payload(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    stage: File,
    payload: Payload,
    selection: StageSelection<'_>,
    check: StageCheck<'_>,
) -> io::Result<bool> {
    match stage.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    verify_private_parent(&stage)?;
    if name.to_str().is_some_and(AtomicLeftover::is_retirement) {
        let file = payload.file.as_ref().ok_or(io::ErrorKind::InvalidData)?;
        match file.try_lock_shared() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    if !check(payload.facts.identity, payload.changed_at)?
        || sole_entry(&stage)?.as_ref() != Some(&payload.name)
    {
        return Ok(false);
    }
    parent.verify_record_target(root, name, None)?;
    require_entry(&parent.folder, name, &stage)?;
    if let Some(file) = &payload.file {
        // Mirror copies and retirements keep their mode. A macOS clone can
        // retain its source mode until the first chmod. The private stage
        // protects these owned, isolated files.
        if payload.name != Path::new(CONTENTS)
            || matches!(selection, StageSelection::Mirror)
            || (cfg!(target_os = "macos") && matches!(selection, StageSelection::Copies))
        {
            verify_owned_file(file)?;
        } else {
            verify_private_file(file)?;
        }
        if crate::file_facts_of(file)? != payload.facts {
            return Ok(false);
        }
        unlink_entry(&stage, &payload.name, file, UnlinkatFlags::NoRemoveDir)?;
    } else {
        payload.verify_empty(&stage, &payload.name, false)?;
        unlinkat(&stage, &payload.name, UnlinkatFlags::NoRemoveDir)?;
    }
    unlink_entry(&parent.folder, name, &stage, UnlinkatFlags::RemoveDir)?;
    Ok(true)
}

// Never claim an empty directory between mkdir and lock, a child awaiting
// publication or an unmarked retirement that might require restoration.
fn select_payload(
    parent: &File,
    stage: &File,
    stage_name: &Path,
    selection: StageSelection<'_>,
) -> io::Result<Option<Payload>> {
    verify_private_parent(stage)?;
    let Some(name) = sole_entry(stage)? else {
        return Ok(None);
    };
    let retired = name
        .to_str()
        .is_some_and(|name| name.starts_with(RETIRED_PREFIX));
    if !retired && (matches!(selection, StageSelection::Retirements) || name != Path::new(CONTENTS))
    {
        return Ok(None);
    }
    let entry = fstatat(stage, &name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if entry.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(None);
    }
    let payload = if entry.st_mode == libc::S_IFREG {
        let Some(empty) = Payload::empty(stage, &name)? else {
            return Ok(None);
        };
        empty
    } else {
        let RegularFileOpen::Opened(file) = open_in_folder(stage, &name, MountPolicy::StayOnMount)?
        else {
            return Ok(None);
        };
        verify_owned_file(&file)?;
        Payload::from_open(file, &name)?
    };
    let stage_name = stage_name.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    if retired && name != Path::new(&retired_name(parent, stage, stage_name, &payload.facts)?) {
        return Ok(None);
    }
    Ok(Some(payload))
}

fn sole_entry(stage: &File) -> io::Result<Option<PathBuf>> {
    // An independent descriptor starts at the beginning for each listing.
    let mut names = entry_names(open_tree_folder(stage, Path::new("."))?)?;
    let first = names.next().transpose()?;
    if names.next().transpose()?.is_some() {
        return Ok(None);
    }
    Ok(first.map(PathBuf::from))
}

// Rename can change ctime. Bind the claim to the destination, the private
// stage and the selected file's facts unaffected by the move.
fn retired_name(
    parent: &File,
    stage: &File,
    stage_name: &str,
    file: &FileFacts,
) -> io::Result<String> {
    let parent = crate::open_file_identity(parent)?;
    let directory = crate::open_file_identity(stage)?;
    let facts = format!(
        "{RETIRED_PREFIX}{:x}-{:x}-{:x}-{:x}-{:x}-{:x}",
        parent.volume, parent.file, directory.file, file.identity.file, file.size, file.modified,
    );
    if !AtomicLeftover::is_retirement(stage_name) {
        return Ok(facts);
    }
    // Bind the exact temporary spelling without lengthening the component
    // for long target names. A renamed stage cannot change its owning sweep.
    let mut digest = Sha256::new();
    digest.update(facts.as_bytes());
    digest.update([0]);
    digest.update(stage_name.as_bytes());
    Ok(format!(
        "{RETIRED_PREFIX}atomic-{}",
        base16ct::lower::encode_string(&digest.finalize())
    ))
}
