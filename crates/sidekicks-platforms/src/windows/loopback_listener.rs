//! The loopback TCP listener on Windows that keeps its port from one start to the next. Every
//! bind takes its address for itself alone (`SO_EXCLUSIVEADDRUSE`) and none reuses one
//! (`SO_REUSEADDR`), which on Windows lets a later socket bind a port another socket holds.

use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::windows::io::AsRawSocket as _;

use tokio::net::{TcpListener, TcpSocket};
use windows_sys::Win32::Networking::WinSock::{
    SO_EXCLUSIVEADDRUSE, SOCKET, SOCKET_ERROR, SOL_SOCKET, WSAEACCES, WSAGetLastError, setsockopt,
};

/// How many connections the listener queues before it accepts them, as Tokio's own bind does.
const LISTEN_BACKLOG: u32 = 1024;

/// Whether the kept port is probed before retrying a bind. On Windows, the retry cannot pass
/// closing connections, so the probe avoids another bind when a listener answers.
pub const NEEDS_LOOPBACK_HOLDER_PROBE: bool = true;

/// A listener on `127.0.0.1:<port>`, `0` for a port the system picks, bound for its address alone.
/// A kept port is first bound alone on the wildcard address and let go, since a bind on loopback
/// alone shares the port of the same user's wildcard holder. The port's own closing connections
/// hold it until they end, so `passes_closing_connections` binds the same way. Runs inside a tokio
/// runtime. Fails with `AddrInUse` where the port is held, and with the bind's error otherwise.
pub fn bind_loopback_listener(
    port: u16,
    _passes_closing_connections: bool,
) -> io::Result<TcpListener> {
    listen((Ipv4Addr::LOCALHOST, port).into())
}

/// Reserve the IPv6 loopback address exclusively at the same number as IPv4.
pub(crate) fn bind_ipv6_loopback(port: u16) -> io::Result<TcpListener> {
    listen((Ipv6Addr::LOCALHOST, port).into())
}

fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    if address.port() != 0 {
        let wildcard = if address.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, address.port()))
        } else {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, address.port()))
        };
        drop(bind_alone(wildcard)?);
    }
    bind_alone(address)?.listen(LISTEN_BACKLOG)
}

// A socket bound at `address` for that address alone. Another account's holder refuses the bind
// with `WSAEACCES` where the same account's would answer `WSAEADDRINUSE`, so both read as
// `AddrInUse`.
fn bind_alone(address: SocketAddr) -> io::Result<TcpSocket> {
    let socket = if address.is_ipv6() {
        TcpSocket::new_v6()?
    } else {
        TcpSocket::new_v4()?
    };
    // `SOCKET` is pointer-sized, so on the 64-bit Windows the daemon builds for every handle fits.
    let handle = SOCKET::try_from(socket.as_raw_socket())
        .expect("a socket handle fits in the system's socket type");
    let is_exclusive: i32 = 1;
    // SAFETY: the socket is open for the call, and the option's value is a live `i32` of the size
    // given, which the call only reads.
    let status = unsafe {
        setsockopt(
            handle,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            (&raw const is_exclusive).cast(),
            i32::try_from(size_of::<i32>()).expect("an i32's size fits in an i32"),
        )
    };
    if status == SOCKET_ERROR {
        // SAFETY: the call takes nothing and reads this thread's last socket error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    socket.bind(address).map_err(|error| {
        if error.raw_os_error() == Some(WSAEACCES) {
            io::Error::new(ErrorKind::AddrInUse, error)
        } else {
            error
        }
    })?;
    Ok(socket)
}

/// Uses Windows' existing route only after confirming a WSL relay or mirrored loopback.
/// Otherwise reserves the requested port, or the next free number in its family.
pub(crate) async fn reserve_forward(
    address: SocketAddr,
    allow_existing: bool,
) -> io::Result<Option<TcpListener>> {
    use std::time::Duration;

    use super::listening_sockets::{Owner, owner};

    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(ErrorKind::InvalidInput.into());
    }
    let read_owner = || tokio::task::spawn_blocking(move || owner(address));
    let before = if allow_existing {
        read_owner().await??
    } else {
        Owner::Other
    };
    // A mirrored socket can accept connections without any entry in the Windows TCP table.
    // Never send data to a conflicting Windows program, even for a mirrored ignored port.
    if before != Owner::Other
        && tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect(address),
        )
        .await
        .is_ok_and(|attempt| attempt.is_ok())
        && read_owner().await?? == before
    {
        return Ok(None);
    }
    let mut candidate = address;
    loop {
        match listen(candidate) {
            Ok(listener) => return Ok(Some(listener)),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                let Some(next) = candidate.port().checked_add(1) else {
                    return Err(error);
                };
                candidate.set_port(next);
                tokio::task::yield_now().await;
            }
            Err(error) => return Err(error),
        }
    }
}
