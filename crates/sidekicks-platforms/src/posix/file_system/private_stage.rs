//! A private app write locks its staging directory before creating the payload.
//! Only a locked directory with that payload alone can be swept after interruption.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{Mode, fstatat};
use nix::unistd::UnlinkatFlags;

use super::{
    MountPolicy, StagingFolder, entry_names, open_in_folder, open_tree_folder, require_entry,
    unlink_entry,
};
use crate::posix::private_folder::{verify_private_file, verify_private_parent};
use crate::regular_write::{StageCheck, WritePermissions};
use crate::{AtomicWriteError, ConditionalWrite, HeldFolder, RegularFileOpen, ReplacementMode};

pub(super) use crate::regular_write::STAGE_CONTENTS as CONTENTS;

impl<'a> StagingFolder<'a> {
    pub(super) fn for_write(
        parent: &'a File,
        permissions: WritePermissions<'_>,
    ) -> io::Result<Self> {
        let stage = Self::create(parent)?;
        if permissions.is_private_stage() {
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
            ReplacementMode::Create(bits) => Mode::from_bits_truncate(bits),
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
        crate::posix::private_folder::verify_owned_file(file)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    }
}

impl WritePermissions<'_> {
    fn is_private_stage(self) -> bool {
        match self {
            Self::Conditional(ConditionalWrite::Private(_), _) => true,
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

/// Remove a private write interrupted after creating its payload. Leave live
/// stages and unrelated entries alone. Fail on unsafe access or I/O errors.
pub(crate) fn remove_idle_stage(
    parent: &HeldFolder,
    root: &Path,
    name: &Path,
    check: StageCheck<'_>,
) -> io::Result<bool> {
    let stage = open_tree_folder(&parent.folder, name)?;
    verify_private_parent(&stage)?;
    // An empty directory can still be between mkdir and lock. A staged child
    // belongs to directory creation, and a retired entry may await restoration.
    let contents = Path::new(CONTENTS);
    let entry = fstatat(&stage, contents, AtFlags::AT_SYMLINK_NOFOLLOW)?;
    if entry.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(false);
    }
    let RegularFileOpen::Opened(file) = open_in_folder(&stage, contents, MountPolicy::StayOnMount)?
    else {
        return Ok(false);
    };
    match stage.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(false),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let mut names = entry_names(stage.try_clone()?)?;
    if names.next().transpose()?.as_deref() != Some(contents.as_os_str())
        || names.next().transpose()?.is_some()
    {
        return Ok(false);
    }
    verify_private_parent(&stage)?;
    // The clone has its source's mode until the first chmod. During that
    // interval the locked, owner-only directory protects this single entry.
    if cfg!(target_os = "macos") && check.is_some() {
        crate::posix::private_folder::verify_owned_file(&file)?;
    } else {
        verify_private_file(&file)?;
    }
    parent.verify_record_target(root, name, None)?;
    require_entry(&parent.folder, name, &stage)?;
    if let Some(check) = check
        && !check(&file)?
    {
        return Ok(false);
    }
    unlink_entry(&stage, contents, &file, UnlinkatFlags::NoRemoveDir)?;
    unlink_entry(&parent.folder, name, &stage, UnlinkatFlags::RemoveDir)?;
    Ok(true)
}
