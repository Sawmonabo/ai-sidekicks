//! Publish a whole file through one checked parent directory. Native operations hold
//! that parent during creation, rename and cleanup, including on a refused write.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    AtomicWriteError, ConditionalWrite, EntryIdentity, FileFacts, HeldFolder, RegularFileOpen,
    ReplacementMode, RunFile,
};

const STAGE_PREFIX: &str = ".write-";

/// The single payload in a directory stage, including writes on a guest mount.
pub(crate) const STAGE_CONTENTS: &str = "contents";

/// Recheck a listed payload while its native owner holds the stage.
pub(crate) type StageCheck<'a> = &'a dyn Fn(EntryIdentity, SystemTime) -> io::Result<bool>;

/// Which interrupted publications the caller owns alongside proven retirements.
#[derive(Clone, Copy)]
pub enum StageSelection<'a> {
    /// No publication is reserved in this directory.
    Retirements,
    /// Private writes in a dedicated directory.
    Private,
    /// Only the named record uses target-specific staging here.
    Record(&'a str),
    /// The keeper excludes all writers, including guest copies.
    Copies,
    /// The backup holds the destination lock and preserves each clone's mode.
    Mirror,
}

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
    Clone(&'a File, &'a std::cell::Cell<bool>, CopyAccess<'a>),
}

/// How to place a whole copy after the staged bytes and source are checked.
#[derive(Clone, Copy)]
pub enum CopyAccess<'a> {
    /// Create an owner-only service record under a checked parent.
    Private {
        /// Require a recognized unsupported or cross-volume failure before
        /// falling back to a byte copy.
        require_clone_refusal: bool,
    },
    /// Copy with exact permissions, replacing only the selected file if supplied.
    Exact {
        /// Permission bits for the copy.
        mode: u32,
        /// A previous copy to replace. Without one the name must be vacant.
        replacing: Option<&'a File>,
    },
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

impl CopyAccess<'_> {
    /// Only some callers need to distinguish clone failures from refusals.
    pub(crate) fn check_clone_failure(
        self,
        source: &File,
        target: &Path,
        error: io::Error,
    ) -> io::Result<()> {
        if matches!(
            self,
            Self::Private {
                require_clone_refusal: true
            }
        ) {
            crate::read_clone_refusal(source, target, error)?;
        }
        Ok(())
    }
}

impl WritePermissions<'_> {
    /// Derive the stage name from the target only for private records sharing
    /// their parent with other writers. Fail on invalid text or a random error.
    pub(crate) fn stage_name(self, name: &Path) -> io::Result<String> {
        if matches!(
            self,
            Self::Conditional(ConditionalWrite::CreatePrivateRecord, _)
        ) {
            let target = name.to_str().ok_or(io::ErrorKind::InvalidInput)?;
            let random = getrandom::u64().map_err(io::Error::other)?;
            return Ok(format!("{target}.{random:016x}{TEMPORARY_SUFFIX}"));
        }
        staging_name()
    }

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
            Self::Clone(_, _, access) => match access {
                CopyAccess::Private { .. } => Ok(ReplacementMode::Create(0o600)),
                CopyAccess::Exact { mode, .. } => Ok(ReplacementMode::Exact(mode)),
            },
            Self::Conditional(
                ConditionalWrite::Private(_) | ConditionalWrite::CreatePrivateRecord,
                _,
            ) => Ok(ReplacementMode::Create(0o600)),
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

impl StageSelection<'_> {
    /// Whether the stage belongs to this owner's naming rule. Its actual
    /// contents and idle status still need checking before removal.
    pub fn recognizes(self, name: &str) -> bool {
        self.for_name(Path::new(name)).is_some()
    }

    // A mixed folder never owns generic write payloads. Its named record
    // is the only exception, with the exact suffix emitted by stage_name.
    fn for_name(self, name: &Path) -> Option<Self> {
        if let Self::Record(target) = self {
            let suffix = name
                .to_str()?
                .strip_prefix(target)
                .and_then(|tail| tail.strip_prefix('.'))
                .and_then(|tail| tail.strip_suffix(TEMPORARY_SUFFIX));
            if suffix.is_some_and(|tail| {
                tail.len() == 16
                    && tail
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            }) {
                return Some(self);
            }
            return is_canonical_stage(name).then_some(Self::Retirements);
        }
        is_canonical_stage(name).then_some(self)
    }
}

// Reserve aliases in record directories, but only select the exact spelling
// created by staging_name for inspection or cleanup.
fn is_canonical_stage(name: &Path) -> bool {
    name.to_str().is_some_and(|name| {
        is_regular_write_stage(name) && !name.bytes().any(|byte| byte.is_ascii_uppercase())
    })
}

/// Identifies a regular write's temporary file or directory and its single staged payload.
/// The path is relative to the watched folder, so a selected root is never mistaken for a stage.
pub fn is_regular_write_stage_path(relative: &Path) -> bool {
    let Some(name) = relative.file_name() else {
        return false;
    };
    is_canonical_stage(Path::new(name))
        || (name == STAGE_CONTENTS
            && relative
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|parent| is_canonical_stage(Path::new(parent))))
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
/// entry selected before staging. A skipped write or a lost creation race returns false.
/// Any failure to clean up an unused temporary is reported even after a skip.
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
    /// Stage a copy in this folder. A supported clone initializes the file before
    /// `fill`. Otherwise `fill` receives an empty file. After flushing, check both
    /// the source and the target. Return the handle for checking identity and
    /// metadata, or none on a competing write. Preserve cleanup failures.
    pub fn copy_file_while(
        &self,
        target: &Path,
        access: CopyAccess<'_>,
        source: Option<&File>,
        clone_into: impl FnOnce(&File, &File) -> io::Result<()>,
        fill: impl FnOnce(&mut File, bool) -> io::Result<()>,
        check: impl FnOnce() -> io::Result<()>,
    ) -> Result<Option<File>, AtomicWriteError> {
        use std::io::Seek as _;

        let parent = target
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = Path::new(
            target
                .file_name()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
        );
        check_child_name(name.as_os_str())?;
        let (permissions, original) = match access {
            CopyAccess::Private { .. } => {
                self.verify_record_target(parent, name, None)?;
                (
                    WritePermissions::Conditional(ConditionalWrite::Private(None), None),
                    None,
                )
            }
            CopyAccess::Exact {
                mode,
                replacing: None,
            } => (
                WritePermissions::Regular(ReplacementMode::Exact(mode)),
                None,
            ),
            CopyAccess::Exact {
                mode,
                replacing: Some(file),
            } => {
                let Some(original) = Publishing::take(file)? else {
                    return Ok(None);
                };
                (
                    WritePermissions::Conditional(ConditionalWrite::Replace(file), Some(mode)),
                    Some(original),
                )
            }
        };
        #[cfg(target_os = "macos")]
        let cloned = std::cell::Cell::new(false);
        #[cfg(target_os = "macos")]
        let permissions = {
            let _ = clone_into;
            source.map_or(permissions, |file| {
                WritePermissions::Clone(file, &cloned, access)
            })
        };
        let staged = std::cell::OnceCell::new();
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
                            access.check_clone_failure(source, target, error)?;
                            file.set_len(0)?;
                            false
                        }
                    }
                } else {
                    false
                };
                file.rewind()?;
                fill(file, cloned)?;
                let selected = crate::retain_file_attributes(file)?;
                staged.set(selected).expect("the payload is written once");
                Ok(())
            },
            || {
                match access {
                    CopyAccess::Private { .. } => self.verify_record_target(parent, name, None)?,
                    CopyAccess::Exact { mode, .. } => {
                        let file = staged.get().expect("the payload is ready before the check");
                        if crate::file_mode_of(file)? != mode {
                            return Err(io::ErrorKind::PermissionDenied.into());
                        }
                    }
                }
                check()?;
                Ok(if original.is_some() {
                    RegularFileChange::Replace
                } else {
                    RegularFileChange::Create
                })
            },
            |_| match &original {
                Some(original) => original.permits(target),
                None => Ok(true),
            },
        )?;
        Ok(staged.into_inner().filter(|_| written))
    }

    /// Select a private copy or retirement for an age check. Fail on a
    /// displaced, linked or unsafe stage. Ignore unrelated entries.
    pub fn open_copy_stage(
        &self,
        parent: &Path,
        name: &Path,
        selection: StageSelection<'_>,
    ) -> io::Result<Option<(EntryIdentity, SystemTime)>> {
        check_child_name(name.as_os_str())?;
        if !matches!(
            selection,
            StageSelection::Copies | StageSelection::Retirements
        ) || !is_canonical_stage(name)
        {
            return Ok(None);
        }
        self.verify_record_target(parent, name, None)?;
        #[cfg(unix)]
        {
            crate::posix::file_system::private_stage::open_stage(self, parent, name, selection)
        }
        #[cfg(target_os = "windows")]
        {
            if matches!(selection, StageSelection::Retirements) {
                return Ok(None);
            }
            // Mounted guests can leave directory stages beside native single-file stages.
            let path = parent.join(name);
            let opened = if crate::entry_identity(&path)?.is_folder {
                let stage = HeldFolder::open_stored(parent, &path)?;
                stage.open_isolated_file(&path, Path::new(STAGE_CONTENTS))?
            } else {
                self.open_isolated_file(parent, name)?
            };
            self.require_named_entry(parent)?;
            opened
                .map(|(file, facts)| {
                    Ok((facts.identity, crate::entry_changed_at(&file.metadata()?)?))
                })
                .transpose()
        }
    }

    /// Remove an idle private stage only if its owner still permits the mutation.
    /// Skip unrecognized, live or missing entries. Fail on a displaced or unsafe stage.
    pub fn remove_idle_stage(
        &self,
        parent: &Path,
        name: &Path,
        selection: StageSelection<'_>,
        check: impl Fn(EntryIdentity, SystemTime) -> io::Result<bool>,
    ) -> io::Result<bool> {
        check_child_name(name.as_os_str())?;
        let Some(selection) = selection.for_name(name) else {
            return Ok(false);
        };
        self.verify_record_target(parent, name, None)?;
        match remove_idle_stage(self, parent, name, selection, &check) {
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

    /// Rename an open, single-link file within this parent to an unoccupied name.
    /// Fail on displacement, a refused check, a collision or an unsuccessful rename.
    pub fn rename_regular_file_while(
        &self,
        parent: &Path,
        name: &Path,
        file: &File,
        target: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        check_child_name(target.as_os_str())?;
        self.move_regular_file_while(parent, name, file, self, &parent.join(target), check)
    }

    /// Publish a single-link file under a fresh name in a selected folder on the
    /// same volume. Refuse a changed source or destination, or a failed check.
    pub fn move_regular_file_while(
        &self,
        parent: &Path,
        name: &Path,
        file: &File,
        destination: &HeldFolder,
        path: &Path,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let target = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        check_child_name(name.as_os_str())?;
        check_child_name(target.as_os_str())?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.require_named_entry(parent)?;
        destination.require_named_entry(folder)?;
        #[cfg(target_os = "windows")]
        let pinned = crate::windows::file_system::pin_for_removal(&parent.join(name), file)?;
        #[cfg(target_os = "windows")]
        let file = &pinned;
        let ready = || -> io::Result<()> {
            check()?;
            self.require_named_entry(parent)?;
            destination.require_named_entry(folder)?;
            crate::entry_identity::require_named_entry(&parent.join(name), file)?;
            if crate::file_facts_of(file)?.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        };
        #[cfg(target_os = "windows")]
        destination.publish_temporary(folder, target, file, target, || {
            ready()?;
            Ok(RegularFileChange::Create)
        })?;
        #[cfg(unix)]
        {
            ready()?;
            self.publish_selected_file(name, file, destination, target)?;
        }
        self.require_named_entry(parent)?;
        destination.require_named_entry(folder)?;
        crate::entry_identity::require_named_entry(path, file)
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

    /// Locate one of a retiring directory's final files, including an
    /// interrupted claim. Refuse a changed file, unsafe parent or occupied
    /// claim. A completed unlink leaves neither name.
    pub fn retiring_file_name(
        &self,
        parent: &Path,
        name: &Path,
        expected: FileFacts,
    ) -> io::Result<Option<PathBuf>> {
        self.retiring_file(parent, name, expected)
            .map(|selected| selected.map(|(path, _, _)| path))
    }

    fn retiring_file(
        &self,
        parent: &Path,
        name: &Path,
        expected: FileFacts,
    ) -> io::Result<Option<(PathBuf, File, FileFacts)>> {
        let original = self.open_isolated_file(parent, name)?;
        #[cfg(unix)]
        {
            let claim = self.final_claim(expected)?;
            if let Some((file, facts)) = self.open_isolated_file(parent, &claim)? {
                // Moving the file can change its status time alone.
                if original.is_some()
                    || (FileFacts {
                        changed: facts.changed,
                        ..expected
                    }) != facts
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                return Ok(Some((claim, file, facts)));
            }
        }
        match original {
            Some((file, facts)) if facts == expected => Ok(Some((name.to_owned(), file, facts))),
            Some(_) => Err(io::ErrorKind::InvalidData.into()),
            None => Ok(None),
        }
    }

    /// Remove only the original file or its interrupted claim after the
    /// owner verifies its bytes and remaining siblings. Return false for an
    /// absent file. Fail if its selection changes or a check refuses.
    pub fn remove_retiring_file(
        &self,
        parent: &Path,
        name: &Path,
        expected: FileFacts,
        check: impl FnOnce(&Path, &File, FileFacts) -> io::Result<()>,
    ) -> io::Result<bool> {
        let Some((actual, file, facts)) = self.retiring_file(parent, name, expected)? else {
            return Ok(false);
        };
        #[cfg(unix)]
        {
            check(&actual, &file, facts)?;
            self.finish_claim(parent, &actual, &file, facts)?;
            Ok(true)
        }
        #[cfg(target_os = "windows")]
        self.remove_regular_file_while(parent, &actual, &file, || {
            check(&actual, &file, facts)?;
            if crate::file_facts_of(&file)? != facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(true)
        })
    }

    /// Whether flushing the parent commits child creations and removals to disk.
    /// A write-through rename alone does not cover a Windows directory disposition.
    pub const DURABLE_DIRECTORY_FLUSH: bool = cfg!(unix);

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
