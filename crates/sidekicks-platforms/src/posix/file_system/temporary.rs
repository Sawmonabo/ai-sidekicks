//! Keep temporary names relative to the directory selected before creation.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use nix::fcntl::{OFlag, renameat};
use nix::sys::stat::Mode;

use super::{StagingFolder, rename_exclusive, require_entry};
use crate::held_file::TemporaryAccess;
use crate::posix::private_folder::verify_private_parent;
use crate::regular_write::STAGE_CONTENTS;
use crate::{HeldFolder, HeldTemporary, RegularFileChange};

impl HeldTemporary {
    pub(crate) fn set_copy_permissions(
        &self,
        bits: u32,
        original: Option<&File>,
    ) -> io::Result<()> {
        if let Some(original) = original {
            let before = original.metadata()?;
            let staged = self.file().metadata()?;
            if (before.uid(), before.gid()) != (staged.uid(), staged.gid()) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        self.file()
            .set_permissions(std::fs::Permissions::from_mode(bits))
    }
}

impl HeldFolder {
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
        self.remove_copy_stage(destination, stage)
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
        require_entry(&self.folder, name, file)?;
        if change == RegularFileChange::Replace {
            renameat(&self.folder, name, &self.folder, target)?;
        } else {
            let descriptor = self.folder.as_raw_fd();
            rename_exclusive(descriptor, name, descriptor, target)?;
        }
        Ok(true)
    }

    /// The destination is a unique reservation, never the final user path.
    /// Return a displaced entry only if the original name is still vacant.
    pub(crate) fn claim_selected_file(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        claim: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.publish_temporary(folder, name, file, claim, || {
            check()?;
            self.require_named_entry(folder)?;
            if crate::file_facts_of(file)?.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(RegularFileChange::Create)
        })?;
        if let Err(error) = require_entry(&self.folder, claim, file) {
            let descriptor = self.folder.as_raw_fd();
            rename_exclusive(descriptor, claim, descriptor, name)?;
            return Err(error);
        }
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
