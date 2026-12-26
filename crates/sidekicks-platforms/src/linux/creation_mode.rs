//! Creation permissions and access list checks for regular files in an open directory.

use std::ffi::CStr;
use std::fs::File;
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
        if !self.has_no_default_acl()? {
            return Ok(None);
        }
        let status = Status::from_file("/proc/self/status").map_err(io::Error::other)?;
        Ok(status.umask.map(|mask| requested & !mask & 0o777))
    }

    /// Require a confirmed absence of default permissions. Fail on attribute read errors.
    pub(crate) fn has_no_default_acl(&self) -> io::Result<bool> {
        acl_absent(&self.folder, c"system.posix_acl_default")
    }

    /// Require mode-only file permissions. Fail on attribute read errors.
    pub(crate) fn has_no_file_acl(file: &File) -> io::Result<bool> {
        acl_absent(file, c"system.posix_acl_access")
    }
}

fn acl_absent(file: &File, name: &CStr) -> io::Result<bool> {
    // SAFETY: The descriptor and NUL-terminated name stay live. A zero-size
    // query writes no bytes to the null buffer.
    let size = unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), std::ptr::null_mut(), 0) };
    if size >= 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODATA) => Ok(true),
        Some(libc::EOPNOTSUPP) => Ok(false),
        _ => Err(error),
    }
}
