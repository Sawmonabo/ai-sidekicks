//! Named temporaries hold DELETE without sharing it, through publication or disposal.

use std::fs::File;
use std::io;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_READ_ATTRIBUTES,
};

use super::{StageAccess, discard_open_file, hold_parents, rename_open_file};
use crate::held_file::TemporaryAccess;
use crate::regular_write::verify_parent;
use crate::windows::entry_identity::open_entry_with_access;
use crate::windows::folder_security::FolderSecurity;
use crate::{HeldFolder, HeldTemporary, RegularFileChange};

impl HeldTemporary {
    pub(crate) fn set_copy_permissions(
        &self,
        bits: u32,
        original: Option<&File>,
    ) -> io::Result<()> {
        if let Some(original) = original
            && !FolderSecurity::read(original)?.matches_file(self.file())?
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if bits & 0o222 == 0 {
            let mut permissions = self.file().metadata()?.permissions();
            permissions.set_readonly(true);
            self.file().set_permissions(permissions)?;
        }
        Ok(())
    }
}

impl HeldFolder {
    pub(crate) fn require_copy_access(
        &self,
        folder: &Path,
        original: Option<(&Path, &File)>,
        needs_directory: bool,
    ) -> io::Result<()> {
        let access = if needs_directory {
            FILE_ADD_SUBDIRECTORY
        } else {
            FILE_ADD_FILE
        };
        let opened = open_entry_with_access(folder, access | FILE_READ_ATTRIBUTES)?;
        verify_parent(Some(self), folder, &opened)?;
        if let Some((name, file)) = original {
            drop(super::pin_for_removal(&folder.join(name), file)?);
        }
        Ok(())
    }

    /// Pin a new payload against deletion. Inherit on creation or preserve
    /// the original DACL under an exclusive handle for replacement.
    pub(crate) fn create_copy_child(
        &self,
        folder: &Path,
        name: &Path,
        original: Option<&File>,
    ) -> io::Result<File> {
        let Some(original) = original else {
            return self.create_temporary(folder, name, TemporaryAccess::Mode(0o600), true);
        };
        let parents = hold_parents(folder, name, false)?;
        let opened = parents.last().expect("the open includes the root folder");
        verify_parent(Some(self), folder, opened)?;
        let security = FolderSecurity::read(original)?;
        let file = StageAccess::Private.create(&folder.join(name), true)?;
        if let Err(error) = security.copy_to_stage(&file) {
            discard_open_file(&file, None, 0)?;
            return Err(error);
        }
        Ok(file)
    }

    /// Create a fresh child under the pinned parent. Refuse an occupied name
    /// or a displaced directory.
    pub(crate) fn create_temporary_child(
        &self,
        folder: &Path,
        name: &Path,
        access: TemporaryAccess,
        flush: bool,
    ) -> io::Result<File> {
        let parents = hold_parents(folder, name, false)?;
        let opened = parents.last().expect("the open includes the root folder");
        verify_parent(Some(self), folder, opened)?;
        let stage = match access {
            TemporaryAccess::Private => StageAccess::RunFile,
            TemporaryAccess::Mode(_mode) => StageAccess::Inherit,
        };
        stage.create(&folder.join(name), flush)
    }

    /// Rename by the creating handle with the destination directory pinned.
    /// Fail on displacement, rename failure or a refused replacement.
    pub(crate) fn publish_temporary(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        target: &Path,
        ready: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> io::Result<bool> {
        let parents = hold_parents(folder, name, false)?;
        let opened = parents.last().expect("the open includes the root folder");
        verify_parent(Some(self), folder, opened)?;
        let change = ready()?;
        if change == RegularFileChange::Skip {
            return Ok(false);
        }
        rename_open_file(
            file,
            &folder.join(target),
            change == RegularFileChange::Replace,
        )?;
        Ok(true)
    }

    /// Discard only through the creating handle. Fail on a lost parent or
    /// a refused disposition.
    pub(crate) fn discard_temporary(
        &self,
        folder: &Path,
        name: &Path,
        file: &File,
        _access: TemporaryAccess,
    ) -> io::Result<()> {
        let parents = hold_parents(folder, name, false)?;
        let opened = parents.last().expect("the open includes the root folder");
        verify_parent(Some(self), folder, opened)?;
        discard_open_file(file, None, 0)
    }
}
