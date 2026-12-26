//! A local socket's path checked against `sun_path` on macOS and Linux, and what stands there read,
//! before a bind.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::SocketAddr;
use std::path::Path;

use crate::posix::entry_identity::identity_of;
use crate::socket::path::{LocalSocketAddress, SocketPathEntry, SocketPathRefused};

// The longest path a socket address holds: `sun_path`'s bytes less the NUL that ends it. Neither
// system pads the struct, so `sun_path` runs from its offset to the end: 104 bytes on macOS, 108 on
// Linux.
const SOCKET_PATH_LIMIT: usize =
    size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path) - 1;

/// Resolves an absolute local socket address without opening the socket.
pub fn local_socket_address(path: &Path) -> Option<LocalSocketAddress<'_>> {
    path.is_absolute().then_some(LocalSocketAddress::File(path))
}

/// Checks that `path` names a local socket: no longer than the longest path a socket address holds
/// (103 bytes on macOS, 107 on Linux) and with no NUL. Fails with
/// [`SocketPathRefused::TooLong`] for a longer path, measured first, and with
/// [`SocketPathRefused::Invalid`] for any other refusal.
pub fn check_socket_path(path: &Path) -> Result<(), SocketPathRefused> {
    let observed = path.as_os_str().as_bytes().len();
    if observed > SOCKET_PATH_LIMIT {
        return Err(SocketPathRefused::TooLong {
            limit: SOCKET_PATH_LIMIT,
            observed,
        });
    }
    SocketAddr::from_pathname(path).map_err(SocketPathRefused::Invalid)?;
    Ok(())
}

/// What stands at `path`, read with one `lstat` that never follows a link. Fails with the stat's
/// error other than `NotFound`.
pub fn read_socket_path_entry(path: &Path) -> io::Result<SocketPathEntry> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            Ok(SocketPathEntry::Socket(identity_of(&metadata)))
        }
        Ok(_) => Ok(SocketPathEntry::Other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SocketPathEntry::Absent),
        Err(error) => Err(error),
    }
}

const SHORT_SOCKET_PARENT: &str = "/tmp";

/// Select the resolved temporary root for a private socket directory. Propagate
/// resolution and creation errors. The data path is unused on Unix.
pub fn short_socket_parent<T>(
    _data: &Path,
    name: &OsStr,
    create: impl Fn(&Path, &OsStr) -> io::Result<T>,
) -> io::Result<T> {
    crate::held_folder::check_child_name(name)?;
    create(&crate::real_path(Path::new(SHORT_SOCKET_PARENT))?, name)
}

/// A new folder, removed with everything in it when dropped, short enough that a socket a few
/// folders deep inside it stays under the system's limit: under `/tmp`, since macOS's own
/// temporary folder takes half the limit. Fails with the folder's making error.
pub fn short_socket_folder() -> io::Result<tempfile::TempDir> {
    tempfile::tempdir_in(SHORT_SOCKET_PARENT)
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixListener;

    use super::{check_socket_path, read_socket_path_entry, short_socket_folder};
    use crate::entry_identity;
    use crate::socket::path::{SocketPathEntry, SocketPathRefused};

    // Written out rather than read from the struct, so a wrong measure of `sun_path` fails here.
    const EXPECTED_LIMIT: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

    #[test]
    fn the_socket_path_check_agrees_with_the_system_and_does_not_follow_links() {
        let scratch = short_socket_folder().expect("a scratch folder");
        let folder_bytes = scratch.path().as_os_str().as_bytes().len();
        let name_bytes = EXPECTED_LIMIT - folder_bytes - 1;
        let at_limit = scratch.path().join("s".repeat(name_bytes));
        let past_limit = scratch.path().join("s".repeat(name_bytes + 1));

        check_socket_path(&at_limit).expect("a path at the limit is a socket address");
        let _listener = UnixListener::bind(&at_limit).expect("a listener binds at the limit");
        let refusal = check_socket_path(&past_limit).expect_err("one byte more is refused");

        assert!(
            matches!(
                refusal,
                SocketPathRefused::TooLong { limit: EXPECTED_LIMIT, observed }
                    if observed == EXPECTED_LIMIT + 1
            ),
            "{refusal:?}"
        );

        let file = scratch.path().join("file");
        std::fs::write(&file, b"").expect("the file is written");
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(scratch.path().join("missing"), &link)
            .expect("the link is made");

        let identity = entry_identity(&at_limit)
            .expect("the socket's identity reads")
            .identity;
        for (path, expected) in [
            (at_limit, SocketPathEntry::Socket(identity)),
            (file, SocketPathEntry::Other),
            (link, SocketPathEntry::Other),
            (scratch.path().join("missing"), SocketPathEntry::Absent),
        ] {
            assert_eq!(
                read_socket_path_entry(&path).expect("the path's entry reads"),
                expected,
                "{path:?}"
            );
        }
    }
}
