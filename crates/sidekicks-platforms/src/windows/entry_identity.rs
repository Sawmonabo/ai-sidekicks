//! Which entry a path names on Windows: its volume serial and 128-bit file id with its kind and
//! facts, read from one handle opened on the entry itself, never on a link's target; and the same
//! identity of an open file, with whether it is marked for deletion.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::path::Path;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileAttributeTagInfo,
    FileIdInfo, FileStandardInfo, ReOpenFile,
};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

use crate::entry_identity::{EntryIdentity, IdentifiedEntry};
use crate::windows::file_information::read_information;

// The reparse-tag bit that marks a name surrogate: a link or a junction, which names another
// entry. A reparse point without it (a cloud-file placeholder) is the entry itself.
const NAME_SURROGATE_TAG_BIT: u32 = 0x2000_0000;

/// Retain the stage by handle without carrying a writer past publication.
/// Attribute access is independent of data sharing. Share all existing rights
/// so even an exclusive writer can settle its timestamps on close.
pub(crate) fn retain_attributes(file: &File) -> io::Result<File> {
    reopen_with_access(file, FILE_READ_ATTRIBUTES)
}

/// Request different rights on this file, even if its name changed. Share
/// the existing opens and return the system error if the request is refused.
pub(crate) fn reopen_with_access(file: &File, access: u32) -> io::Result<File> {
    // SAFETY: the source handle is live throughout the synchronous reopen.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile transfers a new owned handle on success.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// The identity, kind and facts of the entry at `path`, all read from one handle opened on the
/// entry itself, so a link or a junction reads as not a folder, as std's `symlink_metadata` reads
/// it. The file id is the 128-bit one, since the 64-bit index is not unique on `ReFS`. Fails with
/// the system's error from the open or a read, `NotFound` when nothing is there.
pub fn entry_identity(path: &Path) -> io::Result<IdentifiedEntry> {
    let opened = open_entry(path)?;
    let identity = open_file_identity(&opened)?;
    let attributes: FILE_ATTRIBUTE_TAG_INFO = read_information(&opened, FileAttributeTagInfo)?;
    let metadata = opened.metadata()?;
    let is_link = attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && attributes.ReparseTag & NAME_SURROGATE_TAG_BIT != 0;
    Ok(IdentifiedEntry {
        is_folder: attributes.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 && !is_link,
        identity,
        metadata,
    })
}

/// Whether the entry at `path`, never followed, is a junction: a reparse point tagged as a mount
/// point. Fails with the system's error from the open or the read, `NotFound` when nothing is
/// there.
pub(crate) fn is_junction(path: &Path) -> io::Result<bool> {
    let attributes: FILE_ATTRIBUTE_TAG_INFO =
        read_information(&open_entry(path)?, FileAttributeTagInfo)?;
    Ok(
        attributes.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && attributes.ReparseTag == IO_REPARSE_TAG_MOUNT_POINT,
    )
}

/// The identity of the entry at `path` alone, read from one handle opened on the entry itself as
/// [`entry_identity`] opens it. Fails with the system's error from the open or the read, `NotFound`
/// when nothing is there.
pub(crate) fn named_identity(path: &Path) -> io::Result<EntryIdentity> {
    open_file_identity(&open_entry(path)?)
}

/// The identity of the open file `file`, equal to [`entry_identity`]'s of any name that still
/// names it: the volume serial and the 128-bit file id. Fails with the system's error from the
/// read.
pub fn open_file_identity(file: &File) -> io::Result<EntryIdentity> {
    let identity: FILE_ID_INFO = read_information(file, FileIdInfo)?;
    Ok(EntryIdentity {
        volume: identity.VolumeSerialNumber,
        file: u128::from_le_bytes(identity.FileId.Identifier),
    })
}

/// Whether the open file `file` is marked for deletion once its last handle closes, as a removal
/// leaves a file another handle still holds where deletes are not POSIX ones. Fails with the
/// system's error from the read.
pub(crate) fn is_marked_for_deletion(file: &File) -> io::Result<bool> {
    let standard: FILE_STANDARD_INFO = read_information(file, FileStandardInfo)?;
    Ok(standard.DeletePending)
}

/// Opens the entry itself for metadata reads without following a link. Fails with the system's
/// open error.
pub(crate) fn open_entry(path: &Path) -> io::Result<File> {
    open_entry_with_access(path, FILE_READ_ATTRIBUTES)
}

/// Open a file or directory itself for the requested metadata access.
/// Refuse unsupported rights and propagate any native open error.
pub(crate) fn open_entry_with_access(path: &Path, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}
