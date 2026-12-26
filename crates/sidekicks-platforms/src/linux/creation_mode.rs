//! The permissions a new regular file would get in an open directory.

use std::io;
use std::os::fd::AsRawFd;

use procfs_core::FromRead as _;
use procfs_core::process::Status;

use crate::HeldFolder;

impl HeldFolder {
    /// Project a creation mode without creating a file or changing the process mask.
    /// A default ACL overrides the mask. Leave the mode unknown when the directory
    /// has one or the filesystem cannot report it. Fails on other read errors.
    pub fn creation_mode(&self, requested: u32) -> io::Result<Option<u32>> {
        // SAFETY: The directory descriptor and NUL-terminated attribute name
        // stay live. A zero-size query writes no bytes to the null buffer.
        let size = unsafe {
            libc::fgetxattr(
                self.folder.as_raw_fd(),
                c"system.posix_acl_default".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if size >= 0 {
            return Ok(None);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENODATA) => {}
            Some(libc::EOPNOTSUPP) => return Ok(None),
            _ => return Err(error),
        }
        let status = Status::from_file("/proc/self/status").map_err(io::Error::other)?;
        Ok(status.umask.map(|mask| requested & !mask & 0o777))
    }
}
