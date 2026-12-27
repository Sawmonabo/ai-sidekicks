//! A secret handed to a child on a pipe it inherits, named by the descriptor's number in one
//! variable, so the secret shows in no argument and no environment another process reads.

use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::{FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::unistd::getuid;

use crate::posix::spawn::above_placed_descriptors;

/// The hand-over of a secret to a child on a pipe it inherits, which macOS and Linux supply.
#[derive(Clone, Copy, Debug)]
pub struct SecretPipe(());

/// The secret pipe this system supplies, which macOS and Linux always do.
pub fn secret_pipe() -> Option<SecretPipe> {
    Some(SecretPipe(()))
}

/// Makes a pipe holding the full secret, returning its read end still close-on-exec.
/// Fails with the system's error if the whole secret cannot be buffered before launch.
pub(crate) fn make_secret_pipe(secret: &[u8]) -> io::Result<OwnedFd> {
    let (reader, mut writer) = io::pipe()?;
    // A valid token can exceed the system's initial pipe capacity. There is no
    // reader until the child starts, so never wait here on the shared spawner.
    fcntl(&writer, FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).map_err(io::Error::from)?;
    #[cfg(target_os = "linux")]
    crate::linux::secret_pipe::fit_secret(&writer, secret.len())?;
    writer.write_all(secret)?;
    drop(writer);
    above_placed_descriptors(OwnedFd::from(reader))
}

/// Secures an inherited bootstrap pipe before any other children start. Refuses
/// standard streams, descriptors already marked close-on-exec, other file types
/// and a different reported UID.
pub(crate) fn inherited_pipe(descriptor: RawFd) -> io::Result<File> {
    let pipe = inherited_file(descriptor)?;
    if !pipe.metadata()?.file_type().is_fifo() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(pipe)
}

/// Secures the original across exec and duplicates only a caller-owned inherited descriptor.
pub(crate) fn inherited_file(descriptor: RawFd) -> io::Result<File> {
    if descriptor <= libc::STDERR_FILENO {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: the system checks this descriptor number. No pointer is passed.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & libc::FD_CLOEXEC != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // The selector comes from outside this process. Never adopt or close a
    // descriptor on its authority. Secure the original until exec or exit,
    // then own only a private duplicate, including on validation errors.
    // SAFETY: fcntl validates the number and takes only integer arguments.
    if unsafe { libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fcntl returns a fresh close-on-exec descriptor on success.
    let copy = unsafe { libc::fcntl(descriptor, libc::F_DUPFD_CLOEXEC, libc::STDERR_FILENO + 1) };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this successful duplication gave us sole ownership of copy.
    let file = unsafe { File::from_raw_fd(copy) };
    if file.metadata()?.uid() != getuid().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}
