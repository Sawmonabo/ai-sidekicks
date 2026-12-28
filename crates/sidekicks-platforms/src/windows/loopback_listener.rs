//! The loopback TCP listener on Windows that keeps its port from one start to the next. Every
//! bind takes its address for itself alone (`SO_EXCLUSIVEADDRUSE`) and none reuses one
//! (`SO_REUSEADDR`), which on Windows lets a later socket bind a port another socket holds.

use std::collections::HashSet;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::windows::io::AsRawSocket as _;
use std::time::Duration;

use tokio::net::{TcpListener, TcpSocket};
use windows_sys::Win32::Networking::WinSock::{
    SO_EXCLUSIVEADDRUSE, SOCKET, SOCKET_ERROR, SOL_SOCKET, WSAEACCES, WSAGetLastError, setsockopt,
};

use super::listening_sockets::{Owner, owner};
use crate::wsl::loopback::NetworkingMode;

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
    occupied: &HashSet<SocketAddr>,
    mode: Option<NetworkingMode>,
    rechecking_direct: bool,
) -> io::Result<Option<TcpListener>> {
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(ErrorKind::InvalidInput.into());
    }
    if let Some(mode) = mode
        && (rechecking_direct || !occupied.contains(&address))
    {
        match direct_route(address, mode).await {
            Ok(true) => return Ok(None),
            Ok(false) => {}
            Err(error) => tracing::debug!(
                error = &error as &dyn std::error::Error,
                "Could not confirm the owner of WSL's loopback route"
            ),
        }
    }
    for port in address.port()..=u16::MAX {
        let candidate = SocketAddr::new(address.ip(), port);
        // Mirrored ports in use by another page may still be bindable on Windows.
        if occupied.contains(&candidate) {
            continue;
        }
        match listen(candidate) {
            Ok(listener) => return Ok(Some(listener)),
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                tokio::task::yield_now().await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(ErrorKind::AddrInUse.into())
}

async fn direct_route(address: SocketAddr, mode: NetworkingMode) -> io::Result<bool> {
    const PROBE_WAIT: Duration = Duration::from_millis(300);
    let read_owner = || tokio::task::spawn_blocking(move || owner(address));
    let mut before = read_owner().await??;
    if matches!(mode, NetworkingMode::Nat) && before == Owner::None {
        // Discovery may have seen the bind before the relay learned about it.
        tokio::time::sleep(PROBE_WAIT).await;
        before = read_owner().await??;
    }
    // NAT needs the relay itself. Mirrored loopback has no Windows owner.
    // Check even an ignored port and probe only the listener's actual family.
    let expected = match mode {
        NetworkingMode::Nat => matches!(before, Owner::Relay(_)),
        NetworkingMode::Mirrored => before == Owner::None,
    };
    Ok(expected
        && tokio::time::timeout(PROBE_WAIT, tokio::net::TcpStream::connect(address))
            .await
            .is_ok_and(|attempt| attempt.is_ok())
        && read_owner().await?? == before)
}
