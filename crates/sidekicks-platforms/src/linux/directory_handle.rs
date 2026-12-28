//! Some file systems report no birth time but export a persistent handle
//! that distinguishes reused directory numbers. Read it for comparison only.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use sha2::{Digest as _, Sha256};

use crate::{EntryIdentity, open_file_identity};

// Linux's file_handle ends in a flexible array. Its length on input is the
// capacity, and on success it is the number of bytes the kernel wrote.
#[repr(C)]
struct Handle {
    header: libc::file_handle,
    bytes: [u8; libc::MAX_HANDLE_SZ as usize],
}

/// Fingerprints a persistent directory handle on file systems that provide one.
/// Only compare it alongside the volume and entry identities. Returns
/// none when unsupported or forbidden. Fails if the directory changed or the
/// kernel could not read it. Never opens anything by a returned handle.
pub(crate) fn directory_handle(
    path: &Path,
    expected: EntryIdentity,
) -> io::Result<Option<[u8; 32]>> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    if open_file_identity(&directory)? != expected {
        return Err(io::Error::other(
            "the directory changed while reading its handle",
        ));
    }
    open_directory_handle(&directory)
}

/// Read the same fingerprint from an already selected directory. Unsupported
/// handles return none. Other kernel failures propagate.
pub(crate) fn open_directory_handle(directory: &File) -> io::Result<Option<[u8; 32]>> {
    let mut handle = Handle {
        header: libc::file_handle {
            handle_bytes: libc::MAX_HANDLE_SZ as libc::c_uint,
            handle_type: 0,
            f_handle: [],
        },
        bytes: [0; libc::MAX_HANDLE_SZ as usize],
    };
    // The mount id is local to the mount namespace and can change over a reboot.
    let mut mount = 0;
    // SAFETY: AT_EMPTY_PATH addresses the live directory descriptor. The
    // NUL-terminated name, mount output and writable repr(C) header with
    // handle_bytes bytes following it remain valid for the whole call.
    let result = unsafe {
        libc::name_to_handle_at(
            directory.as_raw_fd(),
            c"".as_ptr(),
            std::ptr::from_mut(&mut handle).cast(),
            &raw mut mount,
            libc::AT_EMPTY_PATH,
        )
    };
    if result != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(
                libc::ENOSYS
                | libc::EOPNOTSUPP
                | libc::EOVERFLOW
                | libc::EINVAL
                | libc::EPERM
                | libc::EACCES,
            ) => Ok(None),
            _ => Err(error),
        };
    }
    let length = handle.header.handle_bytes as usize;
    if length == 0 || length > handle.bytes.len() {
        return Err(io::Error::other("invalid directory handle length"));
    }
    let mut fingerprint = Sha256::new();
    fingerprint.update(handle.header.handle_type.to_le_bytes());
    fingerprint.update(&handle.bytes[..length]);
    Ok(Some(fingerprint.finalize().into()))
}
