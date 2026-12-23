//! A local named pipe or Unix-domain socket's path checked on Windows before a bind.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, Prefix};

use interprocess::local_socket::{GenericFilePath, ToFsName};
use windows_sys::Win32::Networking::WinSock::SOCKADDR_UN;

use crate::socket::path::{LocalSocketAddress, SocketPathEntry, SocketPathRefused};
use crate::windows::socket::unix_domain::read_unix_domain_socket_path_entry;

// The longest path a socket address holds: `sun_path`'s 108 bytes less the NUL that ends it; the
// struct is not padded, so `sun_path` runs from its offset to the end.
const SOCKET_PATH_LIMIT: usize =
    size_of::<SOCKADDR_UN>() - std::mem::offset_of!(SOCKADDR_UN, sun_path) - 1;

/// Normalizes the namespace and ASCII case of a local pipe without a filesystem lookup.
pub fn local_socket_address(path: &Path) -> Option<LocalSocketAddress<'_>> {
    if !is_local_pipe_path(path) {
        return None;
    }
    let mut pipe = OsString::from(r"\\.\pipe\");
    pipe.push(path.file_name()?.to_ascii_lowercase());
    Some(LocalSocketAddress::NamedPipe(pipe.into()))
}

/// Checks that `path` names a local pipe or fits a Unix-domain socket address. A Unix-domain path
/// past 107 bytes fails with [`SocketPathRefused::TooLong`]. An invalid name fails with
/// [`SocketPathRefused::Invalid`].
pub fn check_socket_path(path: &Path) -> Result<(), SocketPathRefused> {
    if is_local_pipe_path(path) {
        return path
            .to_fs_name::<GenericFilePath>()
            .map(drop)
            .map_err(SocketPathRefused::Invalid);
    }
    check_unix_domain_socket_path(path)
}

/// Checks that a Windows `AF_UNIX` address fits, with UTF-8 text and no interior NUL.
/// Fails with `TooLong` past 107 bytes, or `Invalid` for another address error.
pub fn check_unix_domain_socket_path(path: &Path) -> Result<(), SocketPathRefused> {
    if is_local_pipe_path(path) {
        return Err(SocketPathRefused::Invalid(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a Unix-domain socket must name a filesystem path",
        )));
    }
    if let Some(text) = path.to_str()
        && text.len() > SOCKET_PATH_LIMIT
    {
        return Err(SocketPathRefused::TooLong {
            limit: SOCKET_PATH_LIMIT,
            observed: text.len(),
        });
    }
    uds_windows::from_path(path).map_err(SocketPathRefused::Invalid)?;
    Ok(())
}

/// Whether `path` names one pipe in the local pipe namespace.
pub(crate) fn is_local_pipe_path(path: &Path) -> bool {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return false;
    };
    let (Prefix::DeviceNS(namespace) | Prefix::Verbatim(namespace)) = prefix.kind() else {
        return false;
    };
    namespace.eq_ignore_ascii_case(OsStr::new("pipe"))
        && matches!(components.next(), Some(Component::RootDir))
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

/// A new folder, removed with everything in it when dropped, short enough that a socket a few
/// folders deep inside it stays under the system's limit: in the person's temporary folder, whose
/// path leaves room. Fails with the folder's making error.
#[cfg(any(test, feature = "test-support"))]
pub fn short_socket_folder() -> io::Result<tempfile::TempDir> {
    tempfile::tempdir()
}

/// Reads a local pipe name without a filesystem lookup. Otherwise reads the Unix-domain socket
/// path without following a link. Fails with the system's error when the path cannot be read.
pub fn read_socket_path_entry(path: &Path) -> io::Result<SocketPathEntry> {
    if is_local_pipe_path(path) {
        return Ok(SocketPathEntry::NamedPipe);
    }
    read_unix_domain_socket_path_entry(path)
}
