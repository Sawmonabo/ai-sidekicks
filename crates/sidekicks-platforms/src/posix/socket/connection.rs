//! A connection to a local socket on macOS and Linux: the `AF_UNIX` socket file at its path, opened
//! by `interprocess`, for the daemon's own socket and a provider's service alike. A path too long
//! for a socket address is dialed at the socket its links name, as a service that binds a short
//! socket and advertises a long link to it is reached by its own clients.

use std::io;
use std::path::Path;

use interprocess::local_socket::tokio::Stream;
use interprocess::local_socket::traits::StreamCommon as _;
use interprocess::local_socket::traits::tokio::Stream as _;
use interprocess::local_socket::{GenericFilePath, ToFsName as _};

use crate::posix::real_path::real_path;
use crate::posix::socket::path::check_socket_path;
use crate::socket::connection::peer_read_error;
use crate::socket::path::SocketPathRefused;

/// An open `AF_UNIX` stream to a local socket, read and written as tokio's streams are.
pub type UnixDomainStream = Stream;

/// Connect as in [`connect_unix_domain_socket`] and check the kernel's peer credentials
/// before returning the stream. Fail on inspection errors or with `PermissionDenied`
/// unless the listener runs as this account.
pub async fn connect_account_socket(socket_path: &Path) -> io::Result<UnixDomainStream> {
    let stream = connect_unix_domain_socket(socket_path).await?;
    if stream.peer_creds().map_err(peer_read_error)?.euid() != Some(nix::unistd::geteuid().as_raw())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the listener belongs to another account",
        ));
    }
    Ok(stream)
}

/// Connects to the `AF_UNIX` socket at `socket_path`; a path past the longest a socket address
/// holds is dialed at the socket its links name. Fails with the system's error: `NotFound` or
/// `ConnectionRefused` when no socket or no listener is there, a link naming nothing among them,
/// `PermissionDenied` when the socket may not be opened, `InvalidInput` when the path, resolved
/// where too long, is still no socket address.
pub async fn connect_unix_domain_socket(socket_path: &Path) -> io::Result<UnixDomainStream> {
    if matches!(
        check_socket_path(socket_path),
        Err(SocketPathRefused::TooLong { .. })
    ) {
        let link = socket_path.to_owned();
        let real_socket_path = tokio::task::spawn_blocking(move || real_path(&link))
            .await
            .map_err(io::Error::other)??;
        return connect_at(&real_socket_path).await;
    }
    connect_at(socket_path).await
}

// Connects to `socket_path` with no link resolved.
async fn connect_at(socket_path: &Path) -> io::Result<UnixDomainStream> {
    Stream::connect(socket_path.to_fs_name::<GenericFilePath>()?).await
}
