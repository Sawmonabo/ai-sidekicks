//! Local socket connections, including dials that need proof of the serving process.

use std::io;
use std::path::Path;

use crate::{PinnedProcess, UnixDomainStream};

/// A socket paired with the process pinned at connection time.
pub struct PinnedUnixDomainStream {
    stream: UnixDomainStream,
    peer: PinnedProcess,
}

impl PinnedUnixDomainStream {
    /// Connects and pins the peer before handing either to the caller. Returns `None` when
    /// the peer ended. Fails on a refused connect, inspection failure or change of listener.
    pub async fn connect(path: &Path) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            let stream = crate::connect_unix_domain_socket(path).await?;
            tokio::task::spawn_blocking(move || {
                let process = crate::read_peer_process(&stream).map_err(peer_read_error)?;
                Ok(process.map(|peer| Self { stream, peer }))
            })
            .await
            .map_err(io::Error::other)?
        }
        #[cfg(windows)]
        {
            let Some((stream, peer)) = crate::windows::caller_process::connect_pinned(path).await?
            else {
                return Ok(None);
            };
            Ok(Some(Self { stream, peer }))
        }
    }

    /// The open stream and its original peer.
    pub fn into_parts(self) -> (UnixDomainStream, PinnedProcess) {
        (self.stream, self.peer)
    }
}

/// A missing process-table entry after a successful dial never proves the socket is vacant.
pub(crate) fn peer_read_error(error: io::Error) -> io::Error {
    if found_no_listener(&error) {
        io::Error::other(error)
    } else {
        error
    }
}

/// Whether a connect to a local socket failed because nothing listens there: no socket at the
/// path, or a socket file no listener serves.
pub fn found_no_listener(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}
