//! The one loopback connect every forward to a shared port goes through. It takes a port and
//! nothing else, so no caller can name another host or address, and it reaches only this machine's
//! two loopback addresses, never a name a hosts file could point elsewhere.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::wire::integer::Port;
use sidekicks_platforms::wsl::WslStream;
use tokio::net::TcpStream;
use tokio_util::either::Either;
use tokio_util::sync::CancellationToken;

use super::{SharedPort, SharedPorts};

/// A shared port carries raw TCP with the same half-close and credit rules in either place.
pub(crate) type PortStream = Either<TcpStream, WslStream>;

/// Bound discovery and dialing together, including listeners with a full backlog.
const LOOPBACK_CONNECT_LIMIT: Duration = Duration::from_secs(10);

/// An open connection to a shared port's server, with the signal that fires when the port stops
/// being shared, the person removes it or this machine is removed. Its owner ends the forward when
/// the signal fires, by dropping the stream.
#[derive(Debug)]
pub(crate) struct SharedPortConnection {
    stream: PortStream,
    closed: CancellationToken,
}

/// Why a shared port's connection did not open.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SharedPortConnectError {
    /// The port is not on the shared list, so nothing was dialed.
    #[error("port {} is not shared", port.get())]
    NotShared {
        /// The port asked for.
        port: Port,
    },
    /// Neither loopback address took the connection: nothing listens on the port, or a family is
    /// off.
    #[error("nothing on this machine's loopback took the connection (IPv6: {ipv6}; IPv4: {ipv4})")]
    Unreachable {
        /// Why `[::1]` failed.
        ipv6: io::Error,
        /// Why `127.0.0.1` failed.
        ipv4: io::Error,
    },
    /// The identified listener could not be selected, kept, or reached.
    #[error("the shared port's listener is unavailable")]
    Listener(#[from] io::Error),
    /// The loopback attempts took longer than their limit together.
    #[error("the connection to the shared port took longer than its limit")]
    TimedOut,
}

impl SharedPorts {
    /// Resolve and dial under one deadline and close signal. Only single-place hosts try
    /// both local families. A selected listener is final, even if its connect fails.
    pub(super) async fn connect_loopback(
        &self,
        shared: &Arc<SharedPort>,
    ) -> Result<SharedPortConnection, SharedPortConnectError> {
        let closed = shared.closed.child_token();
        let port = shared.port;
        let attempts = async {
            let selected = self.listening_source.resolve(port).await?;
            if let Some(listener) = selected {
                if shared.place.get().is_none() {
                    self.remember(vec![(Arc::clone(shared), listener.place().clone())])
                        .await
                        .map_err(io::Error::other)?;
                }
                if shared.place.get() != Some(listener.place()) || closed.is_cancelled() {
                    return Err(io::Error::from(io::ErrorKind::NotConnected).into());
                }
                return Ok(listener.connect().await?);
            }
            if shared.place.get().is_some() {
                return Err(io::Error::from(io::ErrorKind::NotConnected).into());
            }
            let ipv6 = match connect_without_delay(Ipv6Addr::LOCALHOST.into(), port).await {
                Ok(stream) => return Ok(Either::Left(stream)),
                Err(error) => error,
            };
            connect_without_delay(Ipv4Addr::LOCALHOST.into(), port)
                .await
                .map(Either::Left)
                .map_err(|ipv4| SharedPortConnectError::Unreachable { ipv6, ipv4 })
        };
        let stream = tokio::select! {
            biased;
            () = closed.cancelled() => return Err(SharedPortConnectError::NotShared {port}),
            answer = tokio::time::timeout(LOOPBACK_CONNECT_LIMIT, attempts) => {
                answer.map_err(|_elapsed| SharedPortConnectError::TimedOut)??
            }
        };
        Ok(SharedPortConnection { stream, closed })
    }
}

impl SharedPortConnection {
    /// The stream and its close signal, for the forward's owner to pump one and watch the other.
    /// The signal is this connection's own: canceling it ends nothing else on the port.
    pub(crate) fn into_parts(self) -> (PortStream, CancellationToken) {
        (self.stream, self.closed)
    }
}

// A forward relays a person's keystrokes and a dev server's small frames, which Nagle's delay
// would hold back.
async fn connect_without_delay(address: IpAddr, port: Port) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(SocketAddr::new(address, port.get())).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}
