//! The path an open descriptor names, as macOS reads it back with `F_GETPATH`, and the folder open
//! a held folder keeps for that read.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::entry_identity::require_named_entry;

/// The path the file `descriptor` has open sits at now, as the kernel names it, the target of any
/// link resolved. Fails with the system's error when the descriptor names no file in the file
/// system, as a pipe's or a socket's does not, and with `NotFound` when its file or folder was
/// removed: `F_GETPATH` may still answer the last path a removed entry had, so the path read back
/// counts only while it names the open entry itself.
pub fn read_descriptor_path(descriptor: impl AsFd) -> io::Result<PathBuf> {
    let descriptor = descriptor.as_fd();
    let mut buffer = vec![0_u8; usize::try_from(libc::PATH_MAX).map_err(io::Error::other)?];
    // SAFETY: the descriptor is open for the call, and `F_GETPATH` writes at most `PATH_MAX`
    // bytes, a path ended by a zero byte, into the live buffer that long, which nothing else reads
    // until the call returns.
    let status =
        unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) };
    if status == -1 {
        return Err(io::Error::last_os_error());
    }
    let end = buffer.iter().position(|byte| *byte == 0).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "the path read back has no end")
    })?;
    buffer.truncate(end);
    let path = PathBuf::from(OsString::from_vec(buffer));
    require_named_entry(&path, &File::from(descriptor.try_clone_to_owned()?))?;
    Ok(path)
}

/// Opens the folder at `path` for its path to be read back while it stays open: for events only
/// (`O_EVTONLY`), the open a watcher takes, so it never keeps the folder's volume from being
/// ejected. Fails with the system's open error, as for a path that names no folder.
pub(crate) fn open_held_folder(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EVTONLY | libc::O_DIRECTORY)
        .open(path)
}
