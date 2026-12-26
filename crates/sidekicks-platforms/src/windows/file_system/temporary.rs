//! Named temporaries hold DELETE without sharing it, through publication or disposal.

use std::fs::File;
use std::io;
use std::path::Path;

use super::{StageAccess, discard_open_file, hold_parents, rename_open_file};
use crate::held_file::TemporaryAccess;
use crate::regular_write::verify_parent;
use crate::{HeldFolder, RegularFileChange};

impl HeldFolder {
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
