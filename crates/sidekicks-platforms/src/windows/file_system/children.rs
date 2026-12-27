//! Single-component operations relative to a directory handle. A rename of a parent
//! cannot redirect a child read, creation or removal through the old path.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_DIRECTORY_FILE, FILE_DIRECTORY_INFORMATION,
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    FileDirectoryInformation, NtCreateFile, NtQueryDirectoryFile,
};
use windows_sys::Win32::Foundation::{
    NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, STATUS_NO_MORE_FILES,
    UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::regular_file_open::{LogAccess, RegularFileOpen};
use crate::windows::process_user::{UserOnlyDescriptor, read_user_sid_text};
use crate::windows::wide_text::wide_text;

enum ChildAccess {
    CreateDirectory { private: bool },
    CreateJunction,
    CreateFile { temporary: bool },
    Log(LogAccess),
    Read,
    CheckReserved,
    Remove { list: bool },
}

/// Create a directory with inherited or user-only access and retain the creating handle.
/// Refuse an occupied name without opening it as a new selection.
pub(crate) fn create_held_child(parent: &File, name: &OsStr, private: bool) -> io::Result<File> {
    let mut name = wide_text(name)?;
    let folder = open_child(parent, &mut name, ChildAccess::CreateDirectory { private })?;
    if private && let Err(failure) = crate::windows::private_folder::verify_private_parent(&folder)
    {
        // Only the failure path takes DELETE. Pin the same child against
        // replacement. The disposition itself refuses a nonempty directory.
        let mut discard = || {
            let selected = open_child(parent, &mut name, ChildAccess::Remove { list: false })?;
            if crate::open_file_identity(&selected)? != crate::open_file_identity(&folder)? {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            super::discard_open_file(
                &selected,
                None,
                super::FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
            )
        };
        if let Err(cleanup) = discard() {
            return Err(io::Error::new(
                failure.kind(),
                crate::AtomicWriteError {
                    failure,
                    removal_failure: Some(cleanup),
                },
            ));
        }
        return Err(failure);
    }
    Ok(folder)
}

/// Reserve a new, empty junction directory with inherited access. Allow
/// setting the reparse point and renaming only through the creating handle.
pub(super) fn create_junction(parent: &File, name: &OsStr) -> io::Result<File> {
    open_child(parent, &mut wide_text(name)?, ChildAccess::CreateJunction)
}

/// Make deletion part of the exclusive create, including on process exit.
pub(crate) fn temporary_file(parent: &File, name: &OsStr) -> io::Result<File> {
    open_child(
        parent,
        &mut wide_text(name)?,
        ChildAccess::CreateFile { temporary: true },
    )
}

/// Create one regular file relative to the selected parent. Keep exclusive
/// access through the write and discard only the creating handle on failure.
pub(crate) fn create_file(
    parent: &File,
    name: &OsStr,
    write: impl FnOnce(&File) -> io::Result<()>,
) -> Result<(), crate::AtomicWriteError> {
    let file = open_child(
        parent,
        &mut wide_text(name)?,
        ChildAccess::CreateFile { temporary: false },
    )?;
    if let Err(failure) = write(&file) {
        let removal_failure =
            super::discard_open_file(&file, None, super::FILE_DISPOSITION_FLAG_POSIX_SEMANTICS)
                .err();
        return Err(crate::AtomicWriteError {
            failure,
            removal_failure,
        });
    }
    Ok(())
}

/// Open the child for reading without following a reparse point. Return the open error
/// for a missing or unreadable entry.
pub(super) fn open_for_read(parent: &File, name: &OsStr) -> io::Result<File> {
    open_child(parent, &mut wide_text(name)?, ChildAccess::Read)
}

/// Select every component through its parent handle. Never descend through a
/// reparse point, even when the original directory has been renamed.
pub(crate) fn open_held_file(root: &File, relative: &Path) -> io::Result<RegularFileOpen> {
    let name = relative.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = relative.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut held = None;
    for part in parent.iter() {
        let child = open_for_read(held.as_ref().unwrap_or(root), part)?;
        let metadata = child.metadata()?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Ok(RegularFileOpen::Link);
        }
        if !metadata.is_dir() {
            return Ok(RegularFileOpen::SpecialFile);
        }
        held = Some(child);
    }
    super::classify_file(open_for_read(held.as_ref().unwrap_or(root), name))
}

/// Open a log entry without following links. Fail on competing creation or refused access.
pub(crate) fn open_log_child(parent: &File, name: &Path, access: LogAccess) -> io::Result<File> {
    open_child(
        parent,
        &mut wide_text(name.as_os_str())?,
        ChildAccess::Log(access),
    )
}

// Both enumeration and the child open use the same directory handle.
pub(super) fn next_child(
    folder: &File,
    records: &mut [FILE_DIRECTORY_INFORMATION],
    reserved_child: Option<&OsStr>,
) -> io::Result<Option<File>> {
    let Some((name, attributes)) = next_entry(folder, records)? else {
        return Ok(None);
    };
    if let Some(reserved) = reserved_child
        && OsString::from_wide(name).eq_ignore_ascii_case(reserved)
    {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let list = attributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        == FILE_ATTRIBUTE_DIRECTORY;
    let child = open_child(folder, name, ChildAccess::Remove { list })?;
    if let Some(reserved) = reserved_child {
        // Check short names and case aliases while the entry is pinned, before
        // descending into a directory or setting a delete disposition.
        match open_child(
            folder,
            &mut wide_text(reserved)?,
            ChildAccess::CheckReserved,
        ) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        }
    }
    Ok(Some(child))
}

fn next_entry<'a>(
    folder: &File,
    records: &'a mut [FILE_DIRECTORY_INFORMATION],
) -> io::Result<Option<(&'a mut [u16], u32)>> {
    let capacity = size_of_val(records);
    let offset = std::mem::offset_of!(FILE_DIRECTORY_INFORMATION, FileName);
    loop {
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: the synchronous directory handle, output record and aligned storage
        // remain live until the single-entry query completes.
        let status = unsafe {
            NtQueryDirectoryFile(
                folder.as_raw_handle(),
                std::ptr::null_mut(),
                None,
                std::ptr::null(),
                &raw mut result,
                records.as_mut_ptr().cast(),
                u32::try_from(capacity).expect("one directory entry"),
                FileDirectoryInformation,
                true,
                std::ptr::null(),
                false,
            )
        };
        if status == STATUS_NO_MORE_FILES {
            return Ok(None);
        }
        check_directory_status(status)?;
        let bytes = usize::try_from(records[0].FileNameLength).expect("a 32-bit length");
        if bytes == 0
            || !bytes.is_multiple_of(2)
            || bytes > result.Information.saturating_sub(offset)
            || result.Information > capacity
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let attributes = records[0].FileAttributes;
        // SAFETY: FileName starts on a UTF-16 boundary and the entire name fits the buffer.
        let name = unsafe {
            std::slice::from_raw_parts_mut(
                records.as_mut_ptr().cast::<u8>().add(offset).cast::<u16>(),
                bytes / 2,
            )
        };
        // Skip "." and ".." in the directory stream.
        if matches!(name, [46] | [46, 46]) {
            continue;
        }
        return Ok(Some((name, attributes)));
    }
}

/// Open the directory through retained parent handles. A reparse point never
/// names a directory to enumerate.
pub(crate) fn open_folder_beneath(root: &Path, relative: &Path) -> io::Result<Option<File>> {
    let file = if relative.as_os_str().is_empty() {
        File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root)?
    } else {
        let parents = super::hold_parents(root, relative, false)?;
        open_for_read(
            parents.last().expect("a root is held"),
            relative.file_name().ok_or(io::ErrorKind::InvalidInput)?,
        )?
    };
    let metadata = file.metadata()?;
    Ok(
        (metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            .then_some(file),
    )
}

/// Read individual names through the same retained directory handle.
pub(crate) fn entry_names(
    folder: File,
) -> io::Result<impl Iterator<Item = io::Result<OsString>> + Send> {
    let mut records = vec![FILE_DIRECTORY_INFORMATION::default(); 64];
    Ok(std::iter::from_fn(move || {
        next_entry(&folder, &mut records)
            .and_then(|entry| {
                entry
                    .map(|(name, _)| {
                        let name = OsString::from_wide(name);
                        crate::held_folder::check_child_name(&name)?;
                        Ok(name)
                    })
                    .transpose()
            })
            .transpose()
    }))
}

fn open_child(folder: &File, name: &mut [u16], mode: ChildAccess) -> io::Result<File> {
    if name.is_empty()
        || matches!(name, [46] | [46, 46])
        || name.iter().any(|unit| matches!(*unit, 0 | 47 | 58 | 92))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let length = u16::try_from(size_of_val(name)).map_err(io::Error::other)?;
    let text = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let sharing = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let mut descriptor = None;
    let (access, share, disposition, options, attributes) = match mode {
        ChildAccess::CreateDirectory { private } => {
            if private {
                descriptor = Some(UserOnlyDescriptor::for_folder(&read_user_sid_text()?)?);
            }
            (
                READ_CONTROL,
                sharing,
                FILE_CREATE,
                FILE_DIRECTORY_FILE,
                OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            )
        }
        ChildAccess::CreateJunction => (
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
            OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ),
        ChildAccess::CreateFile { temporary } => (
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            0,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE | if temporary { FILE_DELETE_ON_CLOSE } else { 0 },
            OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ),
        ChildAccess::Log(access) => {
            // FILE_WRITE_DATA would let a child's stale offset leave a hole after a cut.
            let (rights, disposition) = match access {
                LogAccess::Create => {
                    descriptor = Some(UserOnlyDescriptor::for_run_file()?);
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE, FILE_CREATE)
                }
                LogAccess::ReadWrite => (FILE_GENERIC_READ | FILE_GENERIC_WRITE, FILE_OPEN),
                LogAccess::Append => (FILE_APPEND_DATA, FILE_OPEN),
            };
            (
                rights,
                sharing,
                disposition,
                FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
                OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            )
        }
        ChildAccess::Read | ChildAccess::CheckReserved => (
            if matches!(mode, ChildAccess::Read) {
                FILE_GENERIC_READ
            } else {
                0
            },
            sharing,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT,
            OBJ_CASE_INSENSITIVE,
        ),
        ChildAccess::Remove { list } => {
            let access = if list {
                DELETE | FILE_LIST_DIRECTORY
            } else {
                DELETE
            };
            (
                access,
                FILE_SHARE_READ,
                FILE_OPEN,
                FILE_OPEN_REPARSE_POINT,
                0,
            )
        }
    };
    let object = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).expect("an attributes record"),
        RootDirectory: folder.as_raw_handle(),
        ObjectName: &raw const text,
        Attributes: attributes,
        SecurityDescriptor: descriptor.as_ref().map_or(std::ptr::null(), |security| {
            security.as_raw().cast_const().cast()
        }),
        ..OBJECT_ATTRIBUTES::default()
    };
    let mut result = IO_STATUS_BLOCK::default();
    let mut handle = std::ptr::null_mut();
    // SAFETY: the directory, single relative component and optional security descriptor
    // remain valid for the synchronous call. Creation refuses reparses.
    let status = unsafe {
        NtCreateFile(
            &raw mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const object,
            &raw mut result,
            std::ptr::null(),
            0,
            share,
            disposition,
            options | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    check_directory_status(status)?;
    // SAFETY: the successful open transferred ownership of one new handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn check_directory_status(status: NTSTATUS) -> io::Result<()> {
    if status < 0 {
        // SAFETY: this only converts the status value.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    Ok(())
}
