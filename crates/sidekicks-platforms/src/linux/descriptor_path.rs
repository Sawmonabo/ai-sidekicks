//! The path an open descriptor names, as Linux reads it back through `/proc/self/fd`, and the
//! folder open a held folder keeps for that read.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use nix::sys::stat::fstat;

// What the kernel adds to the path of a file removed while it is open.
const DELETED_SUFFIX: &[u8] = b" (deleted)";

/// The path the file `descriptor` has open sits at now, as the kernel names it, the target of any
/// link resolved. Fails with `InvalidInput` when the descriptor names no file in the file system,
/// as a pipe's or a socket's does not, with `NotFound` when its file or folder was removed (a
/// removed folder's link count reads 0, as a removed file's does), and with the system's error when
/// the read is refused.
pub fn read_descriptor_path(descriptor: impl AsFd) -> io::Result<PathBuf> {
    let descriptor = descriptor.as_fd();
    let path = fs::read_link(format!("/proc/self/fd/{}", descriptor.as_raw_fd()))?;
    if !path.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "the descriptor names no file in the file system ({})",
                path.display()
            ),
        ));
    }
    // A file whose own name ends in the suffix is still linked.
    if path.as_os_str().as_bytes().ends_with(DELETED_SUFFIX)
        && fstat(descriptor).map_err(io::Error::from)?.st_nlink == 0
    {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("the descriptor's file was removed ({})", path.display()),
        ));
    }
    Ok(path)
}

/// Opens the folder at `path` read-only, so its path can be read back while it stays open. Fails
/// with the system's open error, as for a path that names no folder.
pub(crate) fn open_held_folder(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
}
