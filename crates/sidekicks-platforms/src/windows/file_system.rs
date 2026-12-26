//! Making, opening, renaming and removing entries on Windows: `create_new_file` makes a file only
//! where nothing stands, `open_regular_file` opens one without following a link,
//! `rename_replacing` renames over a file at the destination and is on disk when it returns, the
//! folder and file links are made, and `remove_tree` removes a path and everything under it, as
//! `rm -rf` does.

use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle as _};
use std::path::Path;

use walkdir::WalkDir;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_INFORMATION, FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_POSIX_SEMANTICS,
    FILE_RENAME_REPLACE_IF_EXISTS,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    FALSE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ,
    FileDispositionInfo, FileDispositionInfoEx, FileRenameInfo, FileRenameInfoEx, MOVE_FILE_FLAGS,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, SYNCHRONIZE,
    SetFileInformationByHandle, WRITE_DAC,
};

use crate::held_folder::FolderRemoval;
use crate::regular_file_open::{RegularFileOpen, ReplacementMode, check_stays_beneath};
use crate::regular_write::{WritePermissions, finish_regular_write, staging_name, verify_parent};
use crate::windows::error_codes::win32_code;
use crate::windows::folder_security::FolderSecurity;
use crate::windows::process_user::UserOnlyDescriptor;
use crate::windows::real_path::verbatim_path;
use crate::{AtomicWriteError, ConditionalWrite, HeldFolder, RegularFileChange};

pub(crate) mod children;

/// Makes a new file at `path`, open for writing; `mode` is unused, since every mode a caller passes
/// leaves the file writable. Fails with `AlreadyExists` when anything is at `path`, or with the
/// open's error.
pub fn create_new_file(path: &Path, _mode: u32) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// Opens a regular file for reading without following reparse points in its path. Fails on an
/// invalid relative path or a file system error other than a missing entry.
pub fn open_regular_file(root: &Path, relative: &Path) -> io::Result<RegularFileOpen> {
    let _parents = match hold_parents(root, relative, false) {
        Ok(held) => held,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(RegularFileOpen::Gone);
        }
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            return Ok(RegularFileOpen::Link);
        }
        Err(error) => return Err(error),
    };
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(relative));
    classify_file(opened)
}

/// Open the child relative to the directory handle that passed the caller's check.
pub(crate) fn open_selected_child(
    root: &Path,
    name: &Path,
    check: impl FnOnce(&File) -> io::Result<()>,
) -> io::Result<RegularFileOpen> {
    let parents = hold_parents(root, name, false)?;
    let folder = parents.last().expect("the open includes the root folder");
    check(folder)?;
    classify_file(children::open_for_read(folder, name.as_os_str()))
}

fn classify_file(opened: io::Result<File>) -> io::Result<RegularFileOpen> {
    let file = match opened {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(RegularFileOpen::Gone);
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(RegularFileOpen::Link);
    }
    if !metadata.is_file() {
        return Ok(RegularFileOpen::SpecialFile);
    }
    Ok(RegularFileOpen::Opened(file))
}

/// Reports whether a real directory stands beneath the root, following no links.
/// Missing entries return false and invalid names or inaccessible entries fail.
pub fn is_folder_beneath(root: &Path, relative: &Path) -> io::Result<bool> {
    let entry = hold_parents(root, relative, false)
        .and_then(|_parents| fs::symlink_metadata(root.join(relative)));
    match entry {
        Ok(metadata) => {
            Ok(metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        }
        Err(error) => match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::InvalidData => {
                Ok(false)
            }
            _ => Err(error),
        },
    }
}

/// Keeps every folder from `root` through the parent of `relative` in place. Refuses junctions
/// and links, and makes missing parents only when `create` is set.
pub(crate) fn hold_parents(root: &Path, relative: &Path, create: bool) -> io::Result<Vec<File>> {
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
    check_stays_beneath(relative)?;
    let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut folder = root.to_path_buf();
    let mut held = Vec::new();
    let open = |path: &Path| {
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
    };
    for part in std::iter::once(None).chain(parent.iter().map(Some)) {
        if let Some(name) = part {
            folder.push(name);
        }
        let file = match open(&folder) {
            Err(error) if create && part.is_some() && error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&folder)?;
                open(&folder)?
            }
            result => result?,
        };
        let metadata = file.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The parent is a reparse point.",
            ));
        }
        if !metadata.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        held.push(file);
    }
    Ok(held)
}

enum StageAccess<'a> {
    Inherit,
    Private,
    RunFile,
    Preserve(&'a File, FolderSecurity),
}

impl<'a> StageAccess<'a> {
    fn select(permissions: WritePermissions<'a>) -> io::Result<Self> {
        match permissions {
            WritePermissions::RunFile(_) => Ok(Self::RunFile),
            WritePermissions::Conditional(ConditionalWrite::Replace(file), _) => {
                Ok(Self::Preserve(file, FolderSecurity::read(file)?))
            }
            WritePermissions::Conditional(ConditionalWrite::Create(bits), _)
                if bits & 0o077 == 0 =>
            {
                Ok(Self::Private)
            }
            WritePermissions::Regular(_)
            | WritePermissions::Conditional(ConditionalWrite::Create(_), _) => Ok(Self::Inherit),
        }
    }

    // An altered destination cancels publication. An unsafe stage is an error.
    fn verify(&self, stage: &File) -> io::Result<bool> {
        match self {
            Self::Inherit => Ok(true),
            Self::Private | Self::RunFile => {
                FolderSecurity::check_private_file(stage).map(|()| true)
            }
            Self::Preserve(original, expected) => {
                if !expected.matches_file(stage)? {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                expected.matches_file(original)
            }
        }
    }

    fn create(&self, path: &Path, flush: bool) -> io::Result<File> {
        let access = DELETE | FILE_GENERIC_READ | FILE_GENERIC_WRITE;
        if matches!(self, Self::Inherit) {
            return OpenOptions::new()
                .write(true)
                .access_mode(access)
                .create_new(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_WRITE_THROUGH)
                .open(path);
        }
        // Clients can open a published service record before this handle closes.
        // Their read handles share our write and delete access. Keep both exclusive
        // here and protect the stage from creation with the user's own descriptor.
        let (descriptor, sharing) = if matches!(self, Self::RunFile) {
            (UserOnlyDescriptor::for_run_file()?, FILE_SHARE_READ)
        } else {
            (UserOnlyDescriptor::new()?, 0)
        };
        let attributes = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).expect("the size fits"),
            lpSecurityDescriptor: descriptor.as_raw(),
            bInheritHandle: FALSE,
        };
        let mut wide = verbatim_path(path)?;
        wide.push(0);
        // SAFETY: the terminated path, attributes and descriptor live through the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access | WRITE_DAC,
                sharing,
                &raw const attributes,
                CREATE_NEW,
                if flush { FILE_FLAG_WRITE_THROUGH } else { 0 },
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW transferred the new file handle to this caller.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

/// Create the scheduler's XML with the same protected grant as a service record.
/// Keep a read handle on the selected file when closing the exclusive writer.
pub(super) fn stage_task_file(
    run: &crate::DaemonRunFolder,
    parent: &HeldFolder,
    path: &Path,
    bytes: &[u8],
) -> io::Result<File> {
    let mut stage = StageAccess::RunFile.create(path, false)?;
    let staged = (|| {
        FolderSecurity::check_private_file(&stage)?;
        run.verify_file(parent, path, &stage)?;
        std::io::Write::write_all(&mut stage, bytes)?;
        let selected = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        run.verify_file(parent, path, &stage)?;
        run.verify_file(parent, path, &selected)?;
        Ok(selected)
    })();
    if staged.is_err() {
        discard_open_file(&stage, None, 0)?;
    }
    staged
}

/// Keep the checked parents in place and bind both the final move and cleanup to the
/// temporary file that received the contents.
pub(crate) fn write_regular_file(
    root: &Path,
    relative: &Path,
    permissions: WritePermissions<'_>,
    selected: Option<&HeldFolder>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<RegularFileChange>,
    permit: impl FnOnce(ReplacementMode) -> io::Result<bool>,
) -> Result<bool, AtomicWriteError> {
    let mode = permissions.mode()?;
    let access = StageAccess::select(permissions)?;
    let parents = hold_parents(root, relative, selected.is_none())?;
    let opened = parents.last().expect("the open includes the root folder");
    let destination = root.join(relative);
    let parent = destination.parent().expect("a file has a parent");
    verify_parent(selected, parent, opened)?;
    // Keep DELETE access exclusively until the temporary file takes its final name or
    // is disposed of. Neither operation reopens the temporary by name.
    let mut file = access.create(&parent.join(staging_name()?), permissions.should_flush())?;
    let mut original_permissions = None;
    let written = (|| -> io::Result<bool> {
        original_permissions = Some(file.metadata()?.permissions());
        if let StageAccess::Preserve(_, security) = &access {
            security.copy_to_stage(&file)?;
        }
        if !access.verify(&file)? {
            return Ok(false);
        }
        write(&mut file)?;
        let (ReplacementMode::Exact(bits) | ReplacementMode::Create(bits)) = mode;
        if bits & 0o222 == 0 {
            let mut permissions = file.metadata()?.permissions();
            permissions.set_readonly(true);
            file.set_permissions(permissions)?;
        }
        if permissions.should_flush() {
            crate::flush_open_file(&file)?;
        }
        let ready = crate::file_facts_of(&file)?;
        let readonly = file.metadata()?.permissions().readonly();
        let change = check()?;
        if change == RegularFileChange::Skip {
            return Ok(false);
        }
        verify_parent(selected, parent, opened)?;
        if ready.link_count != 1
            || crate::file_facts_of(&file)? != ready
            || file.metadata()?.permissions().readonly() != readonly
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if !access.verify(&file)? || !permit(mode)? {
            return Ok(false);
        }
        let replace = change == RegularFileChange::Replace;
        match rename_open_file(&file, &destination, replace) {
            Err(error) if !replace && error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            other => other.map(|()| true),
        }
    })();
    finish_regular_write(written, || {
        discard_open_file(&file, original_permissions, 0)
    })
}

fn unsupported_class(error: &io::Error) -> bool {
    matches!(
        win32_code(error),
        Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
    )
}

// The handle holds DELETE access. An unused read-only file can be removed without
// changing its attributes or reopening a path that could now name something else.
fn discard_open_file(file: &File, original: Option<fs::Permissions>, flags: u32) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE
            | flags,
    };
    let size = u32::try_from(size_of::<FILE_DISPOSITION_INFO_EX>()).expect("a flags word");
    // SAFETY: the open file and the disposition of the given size live through the call.
    let discarded = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&raw const disposition).cast(),
            size,
        )
    };
    if discarded != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !unsupported_class(&error) {
        return Err(error);
    }
    // FAT and some remote volumes only support the original disposition class.
    // Restore writable state only on our still-private, exclusively held temporary.
    if let Some(permissions) = original
        && file.metadata()?.permissions().readonly()
        && crate::file_facts_of(file)?.link_count == 1
    {
        file.set_permissions(permissions)?;
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    let size = u32::try_from(size_of::<FILE_DISPOSITION_INFO>()).expect("a boolean");
    // SAFETY: this live disposition matches the original class and size. The same
    // handle remains open with DELETE access.
    let discarded = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size,
        )
    };
    if discarded == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// FileRenameInfoEx takes a header followed by a variable-length UTF-16 name. Allocate
// whole records for their alignment, leaving room for the complete name after the header.
fn rename_open_file(file: &File, to: &Path, replace: bool) -> io::Result<()> {
    let name = verbatim_path(to)?;
    let bytes = size_of_val(name.as_slice());
    let record_size = size_of::<FILE_RENAME_INFO>();
    let size = record_size
        .checked_add(bytes)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let length =
        u32::try_from(size).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut records = vec![FILE_RENAME_INFO::default(); size.div_ceil(record_size)];
    records[0].FileNameLength = u32::try_from(bytes).expect("the name fits in the record");
    if replace {
        records[0].Anonymous.Flags = FILE_RENAME_REPLACE_IF_EXISTS
            | FILE_RENAME_POSIX_SEMANTICS
            | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE;
    }
    // SAFETY: the name and allocation are disjoint. The field starts within the first
    // record and the allocation includes at least another `bytes` bytes. The call reads
    // no more than `length` bytes through a properly aligned pointer while both the
    // buffer and the file handle remain live.
    let moved = unsafe {
        let buffer = records.as_mut_ptr().cast::<u8>();
        std::ptr::copy_nonoverlapping(
            name.as_ptr().cast::<u8>(),
            buffer.add(std::mem::offset_of!(FILE_RENAME_INFO, FileName)),
            bytes,
        );
        // The header includes one u16 in FileName. Keep its two spare bytes for the
        // terminator outside the FileNameLength count.
        buffer
            .add(std::mem::offset_of!(FILE_RENAME_INFO, FileName) + bytes)
            .write_bytes(0, size_of::<u16>());
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfoEx,
            buffer.cast(),
            length,
        )
    };
    if moved != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !unsupported_class(&error) {
        return Err(error);
    }
    // The original class supports the same name, but has no flag to ignore a
    // read-only destination. Keep that refusal and never relax the destination.
    records[0].Anonymous.Flags = u32::from(replace);
    // SAFETY: the original class takes the same live record and length. The first
    // byte of its flags word now holds ReplaceIfExists.
    let moved = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            records.as_ptr().cast(),
            length,
        )
    };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Pin the file against rename before checking the final contents. A changed
/// entry or failed disposition returns an error. A refused check keeps the file.
pub(crate) fn remove_selected_file(
    selected: &HeldFolder,
    root: &Path,
    name: &Path,
    file: &File,
    check: impl FnOnce() -> io::Result<bool>,
) -> io::Result<bool> {
    let parents = hold_parents(root, name, false)?;
    let folder = parents.last().expect("the open includes the root folder");
    verify_parent(Some(selected), root, folder)?;
    let target = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(root.join(name))?;
    if crate::open_file_identity(&target)? != crate::open_file_identity(file)? {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if !check()? {
        return Ok(false);
    }
    selected.require_named_entry(root)?;
    discard_open_file(&target, None, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS)?;
    Ok(true)
}

/// Removes a checked regular file beneath a real folder while holding its parents in place.
pub fn remove_regular_file(root: &Path, relative: &Path) -> io::Result<()> {
    let _parents = hold_parents(root, relative, false)?;
    fs::remove_file(root.join(relative))
}

/// Whether the entry at `path` has the mode `mode`: always, since Windows keeps no mode and
/// [`create_new_file`] takes none. Never fails.
pub fn has_file_mode(_path: &Path, _mode: u32) -> io::Result<bool> {
    Ok(true)
}

/// The mode of the entry at `path`: `0`, since Windows keeps no mode and [`create_new_file`] takes
/// none. Fails with the stat's error, `NotFound` where nothing is there.
pub fn file_mode(path: &Path) -> io::Result<u32> {
    fs::symlink_metadata(path).map(|_metadata| 0)
}

/// Renames `from` to `to` in one step, written through to disk before it returns: a file at `to` is
/// replaced, including a read-only file where the volume supports the extended rename
/// flags. A folder at `to` is refused, empty or not. Fails with `InvalidInput` when a path
/// holds a NUL, or with the system's error, a move across volumes among them. A read-only
/// destination keeps its attributes on all other names and on failure.
pub fn rename_replacing(from: &Path, to: &Path) -> io::Result<()> {
    match move_entry(from, to, MOVEFILE_REPLACE_EXISTING) {
        Err(refusal)
            if win32_code(&refusal) == Some(ERROR_ACCESS_DENIED) && is_read_only_file(to) =>
        {
            let source = OpenOptions::new()
                .access_mode(DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_WRITE_THROUGH)
                .open(from)?;
            rename_open_file(&source, to, true)
        }
        moved => moved,
    }
}

/// Renames an entry only if the destination is free, leaving its attributes untouched on
/// refusal. Fails with the system error for an occupied name or a failed rename.
pub fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    move_entry(from, to, 0)
}

// Whether a file, never a link, stands at `path` with its read-only attribute set.
fn is_read_only_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().readonly())
}

// Both rename policies use the same path encoding and write through to disk.
fn move_entry(from: &Path, to: &Path, flags: MOVE_FILE_FLAGS) -> io::Result<()> {
    let mut from_units = verbatim_path(from)?;
    from_units.push(0);
    let mut to_units = verbatim_path(to)?;
    to_units.push(0);
    // SAFETY: both paths are NUL-terminated UTF-16 vectors that live until the call returns, and
    // the call reads them only up to their NUL.
    let moved = unsafe {
        MoveFileExW(
            from_units.as_ptr(),
            to_units.as_ptr(),
            flags | MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Pin the selected directory against rename and dispose of permitted entries by handle.
/// A changed root or failed traversal or disposition leaves cleanup incomplete.
pub(crate) fn remove_held_folder(
    selected: &HeldFolder,
    path: &Path,
    removal: FolderRemoval<'_>,
) -> io::Result<()> {
    let root = OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let metadata = root.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    verify_parent(Some(selected), path, &root)?;
    let FolderRemoval::Tree(reserved_child) = removal else {
        // The directory disposition itself refuses contents, including a late creation.
        return discard_open_file(&root, None, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS);
    };
    let mut stack = vec![root];
    // One aligned buffer for the directory record and its variable-length UTF-16 name.
    let mut records = vec![FILE_DIRECTORY_INFORMATION::default(); 64];
    while let Some(folder) = stack.last() {
        let reserved = if stack.len() == 1 {
            reserved_child
        } else {
            None
        };
        if let Some(child) = children::next_child(folder, &mut records, reserved)? {
            let metadata = child.metadata()?;
            if metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                stack.push(child);
            } else {
                discard_open_file(&child, None, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS)?;
            }
        } else {
            if stack.len() == 1 {
                selected.require_named_entry(path)?;
            }
            discard_open_file(folder, None, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS)?;
            drop(stack.pop());
        }
    }
    Ok(())
}

/// Removes `path` and everything under it, as `rm -rf` does: a link or a junction is removed and
/// never followed, and a read-only entry goes too, on a volume without POSIX deletes as well. A
/// path already gone is `Ok`; fails with the stat's or the removal's error, and a failed walk
/// clearing read-only entries is logged while the removal's own refusal returns.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let removed = match remove_entry(path) {
        // A volume without POSIX deletes (FAT, exFAT) refuses a read-only entry; it is made
        // writable and removed once more.
        Err(failure) if failure.kind() == io::ErrorKind::PermissionDenied => {
            match clear_read_only(path) {
                Ok(()) => remove_entry(path),
                // The removal's own refusal, a held file's among them, is what the caller reads.
                Err(walk_failure) => {
                    tracing::warn!(
                        error = &walk_failure as &(dyn Error + 'static),
                        "clearing read-only entries before a removal failed, so the removal's \
                         refusal stands"
                    );
                    Err(failure)
                }
            }
        }
        removed => removed,
    };
    match removed {
        // Missing at the start, or removed meanwhile by another remover.
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Removes the link or junction at `path` itself, never what it leads to: a folder standing there
/// is refused unless empty, and never emptied. Fails with the stat's or the removal's error,
/// `NotFound` where nothing is there.
pub fn remove_link(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.file_type().is_symlink_dir() {
        // A link to a folder or a junction is a folder entry, removed as one.
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

// std's folder removal deletes each entry with its read-only attribute ignored where the volume
// takes POSIX deletes, and never follows a link inside.
fn remove_entry(path: &Path) -> io::Result<()> {
    let file_type = fs::symlink_metadata(path)?.file_type();
    if file_type.is_symlink_dir() {
        // A link to a folder or a junction is a folder entry, removed as one.
        fs::remove_dir(path)
    } else if file_type.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

// Clears the read-only attribute on every entry under `path` that has it, links left alone, so a
// volume without POSIX deletes removes them.
fn clear_read_only(path: &Path) -> io::Result<()> {
    for entry in WalkDir::new(path).follow_root_links(false) {
        let entry = entry?;
        if entry.path_is_symlink() {
            continue;
        }
        let mut permissions = entry.metadata()?.permissions();
        if permissions.readonly() {
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "Windows clears only the read-only attribute"
            )]
            permissions.set_readonly(false);
            fs::set_permissions(entry.path(), permissions)?;
        }
    }
    Ok(())
}

/// A file whose removal, and so its folder's, the system refuses until this is dropped: it is held
/// open with no sharing, so no other handle may delete it.
#[cfg(any(test, feature = "test-support"))]
pub struct UnremovableFile {
    path: std::path::PathBuf,
    _handle: File,
}

#[cfg(any(test, feature = "test-support"))]
impl UnremovableFile {
    /// Makes the file `name` in `folder` and refuses its removal. Fails with the open's error.
    pub fn create_in(folder: &Path, name: &str) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;

        let path = folder.join(name);
        let handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&path)?;
        Ok(Self {
            path,
            _handle: handle,
        })
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Whether this process reads a file or folder whatever its access list says: never on Windows,
/// since a deny entry binds an administrator too unless a read asks for backup rights, which none
/// here does.
#[cfg(any(test, feature = "test-support"))]
pub fn is_superuser() -> bool {
    false
}

/// Makes `link` a junction to the folder `target`, an absolute path, which any process may make,
/// with no developer mode or right to make links. Fails with the system's error, `AlreadyExists`
/// where anything is at `link`; a failure after the junction's empty folder was made removes it.
pub fn make_folder_link(target: &Path, link: &Path) -> io::Result<()> {
    match fs::symlink_metadata(link) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
        Err(failure) => return Err(failure),
    }
    junction::create(target, link).inspect_err(|_| {
        // The junction is made as an empty folder before its target is set, so a failure past
        // that leaves a plain folder in the link's place; a folder never made answers `NotFound`.
        if let Err(removal) = fs::remove_dir(link)
            && removal.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                error = &removal as &(dyn Error + 'static),
                "the empty folder a failed junction left could not be removed"
            );
        }
    })
}

/// Makes `link` a symbolic link to the file `target`, which needs the person's developer mode or
/// the right to make links. Fails with the system's error, which [`is_link_refusal`] reads as the
/// refusal of a process without either.
///
/// [`is_link_refusal`]: crate::is_link_refusal
pub fn make_file_link(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

/// The access-list entry that denies everyone (`S-1-1-0`) the reading of a file and the listing
/// and reading of a folder.
#[cfg(any(test, feature = "test-support"))]
const EVERYONE_READ_DENIAL: &str = "*S-1-1-0:(RD,R)";

/// Whether a path inside a folder [`make_unreadable`] made unreadable still opens, to name what is
/// or is not there: every account holds the bypass-traverse right, so a deny of listing and reading
/// stops no open through the folder.
#[cfg(any(test, feature = "test-support"))]
pub const CAN_OPEN_INSIDE_UNREADABLE_FOLDER: bool = true;

/// Whether a folder holding a file another handle keeps open, as [`create_held_file`] holds one,
/// refuses a rename until the file is closed: always on Windows, which keeps a folder in place
/// while a file inside it is open.
///
/// [`create_held_file`]: crate::create_held_file
#[cfg(any(test, feature = "test-support"))]
pub const DOES_HELD_FILE_REFUSE_RENAME: bool = true;

/// A file or folder no one may read, or list, until this is dropped, when its deny entry is
/// removed.
#[cfg(any(test, feature = "test-support"))]
pub struct UnreadableEntry {
    _denial: EveryoneDenial,
}

/// Makes the file or folder at `path` unreadable until the returned guard drops, through `icacls`,
/// which adds a deny entry for everyone. Fails when `icacls` cannot start or refuses.
#[cfg(any(test, feature = "test-support"))]
pub fn make_unreadable(path: &Path) -> io::Result<UnreadableEntry> {
    Ok(UnreadableEntry {
        _denial: EveryoneDenial::add(path, EVERYONE_READ_DENIAL)?,
    })
}

/// The access-list entry that denies everyone (`S-1-1-0`) the writing of a file and the making of
/// a file or folder inside a folder.
#[cfg(any(test, feature = "test-support"))]
const EVERYONE_WRITE_DENIAL: &str = "*S-1-1-0:(WD,AD)";

/// A file no one may write, or a folder no one may make entries in, until this is dropped, when
/// its deny entry is removed.
#[cfg(any(test, feature = "test-support"))]
pub struct UnwritableEntry {
    _denial: EveryoneDenial,
}

/// Makes the file or folder at `path` unwritable until the returned guard drops, through `icacls`,
/// which adds a deny entry for everyone. Fails when `icacls` cannot start or refuses.
#[cfg(any(test, feature = "test-support"))]
pub fn make_unwritable(path: &Path) -> io::Result<UnwritableEntry> {
    Ok(UnwritableEntry {
        _denial: EveryoneDenial::add(path, EVERYONE_WRITE_DENIAL)?,
    })
}

// A deny entry for everyone on an entry's access list until this drops, when it is removed.
#[cfg(any(test, feature = "test-support"))]
struct EveryoneDenial {
    path: std::path::PathBuf,
}

#[cfg(any(test, feature = "test-support"))]
impl EveryoneDenial {
    // Adds `denial` to the access list of the entry at `path`.
    fn add(path: &Path, denial: &str) -> io::Result<Self> {
        run_icacls(path, &["/deny", denial])?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for EveryoneDenial {
    // `/remove:d *S-1-1-0` removes every deny-everyone entry, so an entry made both unreadable and
    // unwritable loses both at the first drop.
    fn drop(&mut self) {
        run_icacls(&self.path, &["/remove:d", "*S-1-1-0"]).expect("the deny entry is removed");
    }
}

// Runs `icacls <path> <arguments>`; fails when it cannot start or exits with a failure.
#[cfg(any(test, feature = "test-support"))]
fn run_icacls(path: &Path, arguments: &[&str]) -> io::Result<()> {
    let status = std::process::Command::new("icacls")
        .arg(path)
        .args(arguments)
        .stdout(std::process::Stdio::null())
        .status()?;
    if status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!("icacls exited with {status}")))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::rename_replacing;

    // A put-back claims its destination with an empty folder; the rename must not replace it.
    #[test]
    fn a_folder_renamed_onto_an_empty_folder_is_refused_and_both_stay() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let moved = scratch.path().join("moved");
        fs::create_dir(&moved).expect("the moved folder is made");
        fs::write(moved.join("kept"), b"kept").expect("the moved folder's file is written");
        let claimed = scratch.path().join("claimed");
        fs::create_dir(&claimed).expect("the claimed folder is made");

        rename_replacing(&moved, &claimed).expect_err("the rename is refused");

        assert!(moved.join("kept").is_file());
        assert!(claimed.is_dir());
        assert!(
            fs::read_dir(&claimed)
                .expect("the claimed folder reads")
                .next()
                .is_none()
        );
    }
}
