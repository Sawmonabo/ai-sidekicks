//! Publish a whole file through one checked parent directory. Native operations hold
//! that parent during creation, rename and cleanup, including on a refused write.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::atomic_write::TEMPORARY_SUFFIX;
#[cfg(unix)]
use crate::posix::file_system::remove_selected_file;
#[cfg(unix)]
pub(crate) use crate::posix::file_system::write_regular_file;
#[cfg(target_os = "windows")]
use crate::windows::file_system::remove_selected_file;
#[cfg(target_os = "windows")]
pub(crate) use crate::windows::file_system::write_regular_file;
use crate::{AtomicWriteError, HeldFolder, ReplacementMode};

const STAGE_PREFIX: &str = ".write-";

/// The result of checking the destination after the staged file is flushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegularFileChange {
    /// Publish only if the name is vacant. A competing creation is left untouched.
    Create,
    /// Publish over the existing name.
    Replace,
    /// Leave the destination untouched.
    Skip,
}

impl From<io::Error> for AtomicWriteError {
    fn from(failure: io::Error) -> Self {
        Self {
            failure,
            removal_failure: None,
        }
    }
}

/// The same temporary name for a staged file or its private directory on either system.
pub(crate) fn staging_name() -> io::Result<String> {
    let random = getrandom::u64().map_err(io::Error::other)?;
    Ok(format!("{STAGE_PREFIX}{random:016x}{TEMPORARY_SUFFIX}"))
}

/// Whether `name` belongs to the temporary namespace for regular writes. A directory
/// that treats each entry as a record must reserve these names in its validator too.
pub fn is_regular_write_stage(name: &str) -> bool {
    let bytes = name.as_bytes();
    let middle = STAGE_PREFIX.len()..STAGE_PREFIX.len() + 16;
    bytes.len() == middle.end + TEMPORARY_SUFFIX.len()
        && bytes[..middle.start].eq_ignore_ascii_case(STAGE_PREFIX.as_bytes())
        && bytes[middle.end..].eq_ignore_ascii_case(TEMPORARY_SUFFIX.as_bytes())
        && bytes[middle].iter().all(u8::is_ascii_hexdigit)
}

/// Check the opened directory itself against any earlier selection, then its name.
pub(crate) fn verify_parent(
    selected: Option<&HeldFolder>,
    path: &Path,
    opened: &File,
) -> io::Result<()> {
    if let Some(parent) = selected
        && parent.identity()? != crate::open_file_identity(opened)?
    {
        return Err(io::ErrorKind::NotFound.into());
    }
    crate::entry_identity::require_named_entry(path, opened)
}

/// Replace one regular file through a checked parent. Runs the final check after the
/// write and flush. A skipped write or a lost creation race returns false. Any failure
/// to clean up an unused temporary is reported even after a skip.
pub fn replace_regular_file_while(
    root: &Path,
    relative: &Path,
    mode: ReplacementMode,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<RegularFileChange>,
) -> io::Result<bool> {
    regular_result(write_regular_file(root, relative, mode, None, write, check))
}

impl HeldFolder {
    /// Stage a file in this selected parent and check after flushing. A skip or a
    /// competing creation returns false. A displaced parent or failed operation errs.
    pub fn write_regular_file_while(
        &self,
        parent: &Path,
        name: &Path,
        mode: ReplacementMode,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        check: impl FnOnce() -> io::Result<RegularFileChange>,
    ) -> io::Result<bool> {
        check_file_name(name)?;
        regular_result(write_regular_file(
            parent,
            name,
            mode,
            Some(self),
            write,
            check,
        ))
    }

    /// Remove only the open file in this selected parent if `check` still permits it.
    /// Returns false on refusal and fails if either entry changed or removal failed.
    pub fn remove_regular_file_while(
        &self,
        parent: &Path,
        name: &Path,
        file: &File,
        check: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<bool> {
        check_file_name(name)?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        remove_selected_file(self, parent, name, file, check)
    }

    /// Flush changes to this folder. Fail on a displaced name or a flush error.
    pub fn flush(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;

            // A watch handle on macOS cannot be used for the flush.
            let folder = File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(path)?;
            verify_parent(Some(self), path, &folder)?;
            crate::flush_open_file(&folder)?;
        }
        #[cfg(target_os = "windows")]
        crate::flush_folder(path)?;
        self.require_named_entry(path)
    }
}

fn check_file_name(name: &Path) -> io::Result<()> {
    if name.file_name() != Some(name.as_os_str()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

fn regular_result(result: Result<bool, AtomicWriteError>) -> io::Result<bool> {
    result.map_err(|error| {
        if error.removal_failure.is_some() {
            io::Error::other(error)
        } else {
            error.failure
        }
    })
}

/// Remove an unused temporary only through its verified name. Preserve both failures.
pub(crate) fn finish_regular_write(
    written: io::Result<bool>,
    remove: impl FnOnce() -> io::Result<()>,
) -> Result<bool, AtomicWriteError> {
    match written {
        Ok(true) => Ok(true),
        Ok(false) => remove().map(|()| false).map_err(Into::into),
        Err(failure) => Err(AtomicWriteError {
            failure,
            removal_failure: remove().err(),
        }),
    }
}
