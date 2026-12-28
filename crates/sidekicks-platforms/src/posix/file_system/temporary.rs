//! Keep temporary names relative to the directory selected before creation.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use nix::fcntl::{OFlag, renameat};
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, access, geteuid};

use super::{StagingFolder, rename_exclusive, require_entry};
use crate::held_file::TemporaryAccess;
use crate::posix::private_folder::verify_private_parent;
use crate::regular_write::STAGE_CONTENTS;
use crate::{DirectoryIdentity, HeldFolder, HeldTemporary, RegularFileChange};

impl HeldTemporary {
    /// Apply the copy mode by handle. Refuse a change of owner or group on replacement.
    pub(crate) fn set_copy_permissions(
        &self,
        bits: u32,
        original: Option<&File>,
    ) -> io::Result<()> {
        if let Some(original) = original {
            let staged = self.file().metadata()?;
            check_owner(original, staged.uid(), staged.gid())?;
        }
        self.file()
            .set_permissions(std::fs::Permissions::from_mode(bits))
    }
}

fn check_owner(file: &File, user: u32, group: u32) -> io::Result<()> {
    let before = file.metadata()?;
    if (before.uid(), before.gid()) != (user, group) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

impl HeldFolder {
    /// Require write and search access and verify that a replacement can keep its owner and group.
    pub(crate) fn require_copy_access(
        &self,
        folder: &Path,
        original: Option<(&Path, &File)>,
        _needs_directory: bool,
    ) -> io::Result<()> {
        access(folder, AccessFlags::W_OK | AccessFlags::X_OK)?;
        if let Some((_, file)) = original {
            let parent = self.folder.metadata()?;
            // Darwin inherits the parent group. Linux normally uses the
            // process group, except beneath a setgid directory.
            let group = if cfg!(target_os = "macos") || parent.mode() & 0o2000 != 0 {
                parent.gid()
            } else {
                nix::unistd::getegid().as_raw()
            };
            check_owner(file, geteuid().as_raw(), group)?;
        }
        Ok(())
    }

    /// Pin a private copy stage before creating or reclaiming its contents.
    /// Refuse an active, exposed or displaced directory.
    pub(crate) fn lock_copy_stage(&self, path: &Path) -> io::Result<()> {
        self.folder.try_lock().map_err(io::Error::from)?;
        self.verify_copy_stage(path)
    }

    /// Refuse a stage that is no longer private or in its original place.
    pub(crate) fn verify_copy_stage(&self, path: &Path) -> io::Result<()> {
        verify_private_parent(&self.folder)?;
        self.require_named_entry(path)
    }

    /// Publish from the private descriptor, never a selectable sibling in
    /// the destination. Refuse a changed stage, payload or occupied target.
    pub(crate) fn publish_copy_payload(
        &self,
        stage: &Path,
        file: &File,
        destination: &Self,
        target: &Path,
    ) -> io::Result<()> {
        let name = stage.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        self.verify_copy_stage(stage)?;
        require_entry(&destination.folder, name, &self.folder)?;
        require_entry(&self.folder, STAGE_CONTENTS, file)?;
        rename_exclusive(
            self.folder.as_raw_fd(),
            Path::new(STAGE_CONTENTS),
            destination.folder.as_raw_fd(),
            target,
        )?;
        require_entry(&destination.folder, target, file)?;
        self.remove_empty_copy_stage(destination, stage)
    }

    /// Create a fresh child in this directory or fail without opening an occupied entry.
    pub(crate) fn create_temporary_child(
        &self,
        folder: &Path,
        name: &Path,
        access: TemporaryAccess,
        _flush: bool,
    ) -> io::Result<File> {
        self.require_named_entry(folder)?;
        let mode = if let TemporaryAccess::Mode(bits) = access {
            Mode::from_bits_truncate(bits)
        } else {
            Mode::S_IRUSR | Mode::S_IWUSR
        };
        self.create_file(name, OFlag::O_WRONLY, mode)
    }

    /// Rename only the checked temporary within its original parent.
    /// Fail on displacement, rename failure or a refused replacement.
    pub(crate) fn publish_temporary(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        target: &Path,
        ready: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> io::Result<bool> {
        self.require_named_entry(folder)?;
        let change = ready()?;
        if change == RegularFileChange::Skip {
            return Ok(false);
        }
        if change == RegularFileChange::Replace {
            require_entry(&self.folder, name, file)?;
            renameat(&self.folder, name, &self.folder, target)?;
        } else {
            self.publish_selected_file(name, file, self, target)?;
        }
        Ok(true)
    }

    /// Move the verified entry between the two selected directory descriptors.
    pub(crate) fn publish_selected_file(
        &self,
        name: &Path,
        file: &File,
        destination: &Self,
        target: &Path,
    ) -> io::Result<()> {
        require_entry(&self.folder, name, file)?;
        rename_exclusive(
            self.folder.as_raw_fd(),
            name,
            destination.folder.as_raw_fd(),
            target,
        )
    }

    /// Reopen and lock a recorded claim. Refuse an ambiguous, displaced, exposed or busy stage.
    pub(crate) fn claim_stage(
        &self,
        folder: &Path,
        name: &Path,
        directory: Option<DirectoryIdentity>,
    ) -> io::Result<Self> {
        crate::held_folder::check_child_name(name.as_os_str())?;
        let identity = directory
            .filter(|id| !id.is_ambiguous())
            .ok_or(io::ErrorKind::InvalidData)?;
        self.require_named_entry(folder)?;
        let path = folder.join(name);
        let stage = Self::open_stored(folder, &path)?;
        stage.require_identity(&path, identity)?;
        stage.lock_copy_stage(&path)?;
        require_entry(&self.folder, name, &stage.folder)?;
        Ok(stage)
    }

    /// Move directly into the recorded private stage. An interrupted unlink
    /// still leaves the original inside this exact directory.
    pub(crate) fn claim_selected_file(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        claim: &Path,
        directory: Option<DirectoryIdentity>,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let stage = self.claim_stage(folder, claim, directory)?;
        let source = self.folder.as_raw_fd();
        let target = stage.folder.as_raw_fd();
        let contents = Path::new(STAGE_CONTENTS);
        check()?;
        self.require_named_entry(folder)?;
        stage.verify_copy_stage(&folder.join(claim))?;
        if crate::file_facts_of(file)?.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        require_entry(&self.folder, name, file)?;
        rename_exclusive(source, name, target, contents)?;
        if let Err(error) = require_entry(&stage.folder, contents, file) {
            rename_exclusive(target, contents, source, name)?;
            return Err(error);
        }
        stage.flush(&folder.join(claim))?;
        self.require_named_entry(folder)
    }

    /// Retire the selected file through the same guarded move as other held
    /// removals. Refuse a second name, a displaced child or a changed folder.
    pub(crate) fn discard_temporary(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        access: TemporaryAccess,
    ) -> io::Result<()> {
        let check = || {
            if crate::file_facts_of(file)?.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(true)
        };
        // Only a dedicated private folder sweeps generic retirement stages.
        if !matches!(access, TemporaryAccess::Private)
            && let Some(target) = name.to_str().and_then(crate::atomic_write_target_of)
        {
            return self
                .retire_atomic_file_while(folder, name, file, target, check)
                .map(drop);
        }
        self.remove_regular_file_while(folder, name, file, check)
            .map(drop)
    }

    /// A mixed folder may sweep only this target. Keep its spelling even
    /// during the guarded move. Refuse changed selections or a failed lock.
    pub(crate) fn retire_atomic_file_while(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        target: &str,
        check: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<bool> {
        self.require_named_entry(folder)?;
        let (stage, _) = crate::atomic_write::temporary_for(
            folder,
            target.as_ref(),
            crate::held_file::RETIREMENT_SUFFIX,
            |child| {
                let name = child.to_str().ok_or(io::ErrorKind::InvalidInput)?;
                StagingFolder::create(&self.folder, name.to_owned())
            },
        )?;
        // Claim the stage before the owner's final check. A loss here
        // leaves the original temporary in reach of its own sweep.
        stage.folder.try_lock()?;
        require_entry(&self.folder, &stage.name, &stage.folder)?;
        stage.remove_while(self, folder, name, file, check)
    }
}
