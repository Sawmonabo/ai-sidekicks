//! A private app write locks its staging directory before creating the payload.
//! Only a locked directory with that payload alone can be swept after interruption.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

use nix::fcntl::AtFlags;
use nix::sys::stat::fstatat;
use nix::unistd::UnlinkatFlags;

use super::{
    MountPolicy, StagingFolder, entry_names, open_in_folder, open_tree_folder, require_entry,
    unlink_entry,
};
use crate::posix::private_folder::{verify_private_file, verify_private_parent};
use crate::regular_write::WritePermissions;
use crate::{ConditionalWrite, HeldFolder, RegularFileOpen};

pub(super) const CONTENTS: &str = "contents";

impl<'a> StagingFolder<'a> {
    pub(super) fn for_write(
        parent: &'a File,
        permissions: WritePermissions<'_>,
    ) -> io::Result<Self> {
        let stage = Self::create(parent)?;
        if matches!(
            permissions,
            WritePermissions::Conditional(ConditionalWrite::Private(_), _)
        ) {
            stage.folder.try_lock()?;
            require_entry(parent, &stage.name, &stage.folder)?;
        }
        Ok(stage)
    }
}

impl WritePermissions<'_> {
    pub(super) fn verify_payload_access(self, file: &File) -> io::Result<()> {
        if matches!(
            self,
            Self::RunFile(_) | Self::Conditional(ConditionalWrite::Private(_), _)
        ) {
            verify_private_file(file)?;
        }
        Ok(())
    }
}

/// Remove a private write interrupted after creating its payload. Leave live
/// stages and unrelated entries alone. Fail on unsafe access or I/O errors.
pub(crate) fn remove_idle_stage(parent: &HeldFolder, root: &Path, name: &Path) -> io::Result<bool> {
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
    verify_private_file(&file)?;
    parent.verify_record_target(root, name, None)?;
    require_entry(&parent.folder, name, &stage)?;
    unlink_entry(&stage, contents, &file, UnlinkatFlags::NoRemoveDir)?;
    unlink_entry(&parent.folder, name, &stage, UnlinkatFlags::RemoveDir)?;
    Ok(true)
}
