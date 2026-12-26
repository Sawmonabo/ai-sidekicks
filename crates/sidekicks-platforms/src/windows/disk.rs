//! The disk on Windows: the free room on a folder's volume, whether that volume is a network share,
//! the folder SQLite writes its temporary files to, a read at a file offset, a written file
//! (by path, or through a handle open for writing with `flush_open_file`) flushed so it survives a
//! power loss, and no Windows drive mounts; a folder has no flush there, and `rename_replacing` is
//! on disk when it returns.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Wdk::Storage::FileSystem::{
    FileFsFullSizeInformation, NtQueryVolumeInformationFile,
};
use windows_sys::Wdk::System::SystemServices::FILE_FS_FULL_SIZE_INFORMATION;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use crate::windows::entry_identity::reopen_with_access;
use crate::windows::file_facts::open_for_attributes;
use crate::windows::real_path::verbatim_path;
use crate::windows::volume::{is_remote_root, read_volume_root};

/// Whether a reader that keeps a file open reads it through a memory map: never on Windows, where
/// a mapped file cannot be deleted.
pub const SHOULD_MEMORY_MAP_READS: bool = false;

/// A file's flush failed, and so did setting its read-only attribute back afterwards.
#[derive(Debug, thiserror::Error)]
#[error("setting the read-only attribute back after the flush failed too: {restore}")]
pub struct FlushFailure {
    /// The flush's own failure.
    #[source]
    pub flush: io::Error,
    /// The failure setting the file's read-only attribute back.
    pub restore: io::Error,
}

/// The bytes the calling account may still write on the volume holding `folder`, read through a
/// handle the folder opens by its verbatim path, so a folder past 260 characters or one whose name
/// ends in a dot needs no long-path manifest. Fails with `InvalidInput` when the path holds a NUL,
/// with `Other` when the count passes `u64`, and with the system's error when the folder cannot be
/// opened or its volume read.
pub fn volume_free_bytes(folder: &Path) -> io::Result<u64> {
    let verbatim = PathBuf::from(OsString::from_wide(&verbatim_path(folder)?));
    // The query needs no access right, and a folder opens only with backup semantics; std passes a
    // verbatim path to the system as it is.
    let opened = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(verbatim)?;
    let mut status_block = IO_STATUS_BLOCK::default();
    let mut size = FILE_FS_FULL_SIZE_INFORMATION::default();
    let size_length =
        u32::try_from(size_of::<FILE_FS_FULL_SIZE_INFORMATION>()).expect("the size fits in a u32");
    // SAFETY: the handle is the open folder's, alive for the call; the status block and the size
    // buffer are live locals of the lengths given, and the buffer's type is 8-byte aligned.
    let status = unsafe {
        NtQueryVolumeInformationFile(
            opened.as_raw_handle(),
            &raw mut status_block,
            (&raw mut size).cast(),
            size_length,
            FileFsFullSizeInformation,
        )
    };
    if status < 0 {
        // SAFETY: the call takes one plain status value.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(io::Error::from_raw_os_error(code.cast_signed()));
    }
    let free_units =
        u64::try_from(size.CallerAvailableAllocationUnits).map_err(io::Error::other)?;
    let unit_bytes = u64::from(size.SectorsPerAllocationUnit) * u64::from(size.BytesPerSector);
    free_units
        .checked_mul(unit_bytes)
        .ok_or_else(|| io::Error::other("the volume's free room passes 64 bits"))
}

/// The folder SQLite writes its temporary files to, a `VACUUM`'s copy among them: the system's
/// temporary folder.
pub fn sqlite_temporary_folder() -> PathBuf {
    std::env::temp_dir()
}

/// Whether `path` sits on a network share, a mapped drive included, where a change another
/// computer makes may raise no file event: its volume's root, read by its verbatim path, is a
/// remote drive. Fails with `InvalidInput` when the path holds a NUL, and with the system's error
/// when its volume cannot be read.
pub fn is_on_network_file_system(path: &Path) -> io::Result<bool> {
    Ok(is_remote_root(&read_volume_root(path)?))
}

/// Flushes the file at `path` to disk through a write open, which the flush needs; a read-only file
/// (git leaves its packs so) has the attribute cleared for the flush and set back. Fails with the
/// flush's error; when setting the attribute back failed too, the error keeps the flush's kind and
/// wraps a [`FlushFailure`] (reached with `get_ref` or `into_inner`), whose source is the flush's
/// failure. A failure clearing or setting back the attribute alone is its own error.
pub fn flush_file(path: &Path) -> io::Result<()> {
    flush_selected_file(&open_for_attributes(path)?)
}

/// Flush the selected file. Keep the attribute updates on the same handle
/// through a rename, including on a failed write open or flush.
pub(crate) fn flush_selected_file(file: &File) -> io::Result<()> {
    let flush = || flush_open_file(&reopen_with_access(file, FILE_GENERIC_WRITE)?);
    let original_permissions = file.metadata()?.permissions();
    if !original_permissions.readonly() {
        return flush();
    }
    let attributes = reopen_with_access(file, FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)?;
    let mut writable_permissions = original_permissions.clone();
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "Windows clears only the read-only attribute"
    )]
    writable_permissions.set_readonly(false);
    attributes.set_permissions(writable_permissions)?;
    let flushed = flush();
    let restored = attributes.set_permissions(original_permissions);
    match (flushed, restored) {
        (Ok(()), restored) => restored,
        (Err(flush), Ok(())) => Err(flush),
        (Err(flush), Err(restore)) => Err(io::Error::new(
            flush.kind(),
            FlushFailure { flush, restore },
        )),
    }
}

/// Fills `buffer` from `file` at byte `offset`; each read names its own offset, so threads sharing
/// one handle read independently. Fails with `UnexpectedEof` when the file ends first, or with the
/// read's error.
pub fn read_exact_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    // `seek_read` may return fewer bytes than asked, so it is called until the buffer is full.
    while !buffer.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(file, buffer, offset) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(read) => {
                buffer = &mut std::mem::take(&mut buffer)[read..];
                offset += read as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Does nothing: Windows has no flush of a folder's entries, and `rename_replacing` is on disk when
/// it returns. Never fails.
pub fn flush_folder(_folder: &Path) -> io::Result<()> {
    Ok(())
}

/// The folders the Windows drives are mounted at inside a WSL distribution: none, since this is
/// Windows itself. Never fails.
pub fn windows_drive_mounts() -> io::Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

/// Flushes `opened`, a file already open, to disk; the flush needs the handle open for writing.
/// Fails with the flush's error.
pub fn flush_open_file(opened: &File) -> io::Result<()> {
    opened.sync_all()
}
