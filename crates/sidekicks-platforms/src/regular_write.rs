//! Publish a whole file through one checked parent directory. Native operations hold
//! that parent during creation, rename and cleanup, including on a refused write.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::atomic_write::{Publishing, TEMPORARY_SUFFIX};
use crate::held_folder::check_child_name;
#[cfg(unix)]
use crate::posix::file_system::private_stage::remove_idle_stage;
#[cfg(unix)]
use crate::posix::file_system::remove_selected_file;
#[cfg(unix)]
pub(crate) use crate::posix::file_system::write_regular_file;
#[cfg(target_os = "windows")]
use crate::windows::file_system::remove_selected_file;
#[cfg(target_os = "windows")]
pub(crate) use crate::windows::file_system::write_regular_file;
#[cfg(target_os = "windows")]
use crate::windows::private_folder::remove_idle_stage;
use crate::{
    AtomicWriteError, ConditionalWrite, HeldFolder, RegularFileOpen, ReplacementMode, RunFile,
};

const STAGE_PREFIX: &str = ".write-";

/// The single payload in a directory stage, including writes on a guest mount.
pub(crate) const STAGE_CONTENTS: &str = "contents";

/// A copy sweep rechecks the listed payload while the native owner holds it.
pub(crate) type StageCheck<'a> = Option<&'a dyn Fn(&File) -> io::Result<bool>>;

/// Keep the original handle for platforms where mode bits cannot represent access.
#[derive(Clone, Copy)]
pub(crate) enum WritePermissions<'a> {
    /// A private service record, including its durability requirement.
    RunFile(RunFile),
    /// Ordinary publication uses the requested mode.
    Regular(ReplacementMode),
    /// Keep the selected file's access list unless private publication was requested.
    Conditional(ConditionalWrite<'a>, Option<u32>),
    /// On macOS a clone creates the staged file itself, before the writer runs.
    #[cfg(target_os = "macos")]
    PrivateClone(&'a File, &'a std::cell::Cell<bool>),
}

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

impl WritePermissions<'_> {
    /// Only a live stop's progress can be lost on a system crash.
    pub(crate) fn should_flush(self) -> bool {
        !matches!(self, Self::RunFile(RunFile::Stopping))
    }

    /// Select the mode once for staging and the final comparison. Fail on a lost handle.
    pub(crate) fn mode(self) -> io::Result<ReplacementMode> {
        match self {
            Self::RunFile(_) => Ok(ReplacementMode::Create(crate::RUN_FOLDER_FILE_MODE)),
            Self::Regular(mode) => Ok(mode),
            #[cfg(target_os = "macos")]
            Self::PrivateClone(..) => Ok(ReplacementMode::Create(0o600)),
            Self::Conditional(ConditionalWrite::Private(_), _) => {
                Ok(ReplacementMode::Create(0o600))
            }
            Self::Conditional(_, Some(bits)) => Ok(ReplacementMode::Exact(bits)),
            Self::Conditional(ConditionalWrite::Create(bits), None) => {
                Ok(ReplacementMode::Create(bits))
            }
            Self::Conditional(
                ConditionalWrite::Replace(file) | ConditionalWrite::ReplacePreservingAccess(file),
                None,
            ) => crate::file_mode_of(file).map(ReplacementMode::Exact),
        }
    }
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

// Reserve aliases in record directories, but only select the exact spelling
// created by staging_name for inspection or cleanup.
fn is_canonical_stage(name: &Path) -> bool {
    name.to_str().is_some_and(|name| {
        is_regular_write_stage(name) && !name.bytes().any(|byte| byte.is_ascii_uppercase())
    })
}

/// Check the opened directory itself against any earlier selection, then its name.
pub(crate) fn verify_parent(
    selected: Option<&HeldFolder>,
    path: &Path,
    opened: &File,
) -> io::Result<()> {
    if let Some(parent) = selected {
        if parent.identity()? != crate::open_file_identity(opened)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        return parent.require_named_entry(path);
    }
    crate::entry_identity::require_named_entry(path, opened)
}

/// Replace one regular file through a checked parent. Runs the final check after the
/// write and flush. An exact mode restores a saved version and must also match the
/// entry selected before staging. A skipped write or a lost creation race returns false. Any failure
/// to clean up an unused temporary is reported even after a skip.
pub fn replace_regular_file_while(
    root: &Path,
    relative: &Path,
    mode: ReplacementMode,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<RegularFileChange>,
) -> io::Result<bool> {
    let selected;
    let mut permissions = WritePermissions::Regular(mode);
    let mut original = None;
    if let ReplacementMode::Exact(bits) = mode {
        selected = crate::open_regular_file(root, relative)?;
        match &selected {
            RegularFileOpen::Opened(file) => {
                let Some(hold) = Publishing::take(file)? else {
                    return Ok(false);
                };
                original = Some(hold);
                permissions =
                    WritePermissions::Conditional(ConditionalWrite::Replace(file), Some(bits));
            }
            RegularFileOpen::Gone => {
                permissions =
                    WritePermissions::Conditional(ConditionalWrite::Create(bits), Some(bits));
            }
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => return Ok(false),
        }
    }
    regular_result(write_regular_file(
        root,
        relative,
        permissions,
        None,
        write,
        || {
            let change = check()?;
            if matches!(mode, ReplacementMode::Exact(_))
                && (change == RegularFileChange::Replace) != original.is_some()
            {
                return Ok(RegularFileChange::Skip);
            }
            Ok(change)
        },
        |_| match &original {
            Some(hold) => hold.permits(&root.join(relative)),
            None => Ok(true),
        },
    ))
}

impl HeldFolder {
    /// Create a private file without replacing any entry. A supported clone
    /// initializes the stage before `fill`. Otherwise `fill` receives an empty
    /// file. The final check follows the flush. Return the still-open file,
    /// or none if another entry won. Preserve any cleanup error on failure.
    pub fn create_private_file_while(
        &self,
        parent: &Path,
        name: &Path,
        source: Option<&File>,
        clone_into: impl FnOnce(&File, &File) -> io::Result<()>,
        fill: impl FnOnce(&mut File, bool) -> io::Result<()>,
        check: impl FnOnce() -> io::Result<()>,
    ) -> Result<Option<File>, AtomicWriteError> {
        use std::io::Seek as _;

        check_child_name(name.as_os_str())?;
        self.verify_record_target(parent, name, None)?;
        let permissions = WritePermissions::Conditional(ConditionalWrite::Private(None), None);
        #[cfg(target_os = "macos")]
        let cloned = std::cell::Cell::new(false);
        #[cfg(target_os = "macos")]
        let permissions = {
            let _ = clone_into;
            source.map_or(permissions, |file| {
                WritePermissions::PrivateClone(file, &cloned)
            })
        };
        let mut staged = None;
        let written = write_regular_file(
            parent,
            name,
            permissions,
            Some(self),
            |file| {
                #[cfg(target_os = "macos")]
                let cloned = cloned.get();
                #[cfg(not(target_os = "macos"))]
                let cloned = if let Some(source) = source {
                    match clone_into(source, file) {
                        Ok(()) => true,
                        Err(error) => {
                            crate::read_clone_refusal(source, &parent.join(name), error)?;
                            file.set_len(0)?;
                            false
                        }
                    }
                } else {
                    false
                };
                file.rewind()?;
                fill(file, cloned)?;
                staged = Some(file.try_clone()?);
                Ok(())
            },
            || {
                self.verify_record_target(parent, name, None)?;
                check()?;
                Ok(RegularFileChange::Create)
            },
            |_| Ok(true),
        )?;
        Ok(staged.filter(|_| written))
    }

    /// Sweep only in a dedicated app directory where every writer uses
    /// [`ConditionalWrite::Private`] and the stage namespace is reserved.
    /// Skip live, missing or unrecognized stages. Fail on an unsafe parent,
    /// a displaced entry or a filesystem error.
    pub fn remove_idle_write_stage(&self, parent: &Path, name: &Path) -> io::Result<bool> {
        self.remove_checked_stage(parent, name, None)
    }

    /// Select an interrupted private copy for the age check. A mounted guest
    /// can leave a directory stage alongside the host's single-file stages.
    /// Fail if the stage is displaced, linked or unsafe to read.
    pub fn open_copy_stage(
        &self,
        parent: &Path,
        name: &Path,
    ) -> io::Result<Option<(File, crate::FileFacts)>> {
        check_child_name(name.as_os_str())?;
        if !is_canonical_stage(name) {
            return Ok(None);
        }
        self.verify_record_target(parent, name, None)?;
        let path = parent.join(name);
        if !crate::entry_identity(&path)?.is_folder {
            return self.open_isolated_file(parent, name);
        }
        let stage = HeldFolder::open_stored(parent, &path)?;
        let opened = stage.open_isolated_file(&path, Path::new(STAGE_CONTENTS))?;
        self.require_named_entry(parent)?;
        Ok(opened)
    }

    /// Remove an idle private copy only if its payload still passes the listing
    /// check. The caller excludes all keepers, including outstanding guest writes.
    /// Return false for a missing or busy stage, and fail on unsafe storage.
    pub fn remove_idle_copy_stage(
        &self,
        parent: &Path,
        name: &Path,
        check: impl Fn(&File) -> io::Result<bool>,
    ) -> io::Result<bool> {
        self.remove_checked_stage(parent, name, Some(&check))
    }

    fn remove_checked_stage(
        &self,
        parent: &Path,
        name: &Path,
        check: StageCheck<'_>,
    ) -> io::Result<bool> {
        check_child_name(name.as_os_str())?;
        if !is_canonical_stage(name) {
            return Ok(false);
        }
        self.verify_record_target(parent, name, None)?;
        match remove_idle_stage(self, parent, name, check) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.require_named_entry(parent)?;
                Ok(false)
            }
            result => result,
        }
    }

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
        check_child_name(name.as_os_str())?;
        regular_result(write_regular_file(
            parent,
            name,
            WritePermissions::Regular(mode),
            Some(self),
            write,
            check,
            |_| Ok(true),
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
        check_child_name(name.as_os_str())?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        remove_selected_file(self, parent, name, file, check)
    }

    /// Flush changes to this folder. Fail on a displaced name or a flush error.
    pub fn flush(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            // A watch handle on macOS cannot be used for the flush.
            let folder = crate::posix::file_system::open_directory(path)?;
            verify_parent(Some(self), path, &folder)?;
            crate::flush_open_file(&folder)?;
        }
        #[cfg(target_os = "windows")]
        crate::flush_folder(path)?;
        self.require_named_entry(path)
    }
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
