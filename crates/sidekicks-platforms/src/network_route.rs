//! Whether this machine has a route to an address, asked of the system's route table, and which
//! failures mean it has none.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

#[cfg(unix)]
use crate::posix::error_codes::is_address_family_unsupported;
#[cfg(target_os = "windows")]
use crate::windows::error_codes::is_address_family_unsupported;

/// The kinds a connect fails with when no route reaches its address: no route to the network or
/// the host, the network down, or no local address that reaches it.
const NO_ROUTE_KINDS: [io::ErrorKind; 4] = [
    io::ErrorKind::NetworkUnreachable,
    io::ErrorKind::HostUnreachable,
    io::ErrorKind::NetworkDown,
    io::ErrorKind::AddrNotAvailable,
];

/// Whether this machine's route table holds a route to `address`, read from a datagram socket's
/// connect, which sends no packet; an address family the system has turned off has none. Fails
/// with the socket's own error, or the connect's for any answer but no route.
pub fn has_network_route(address: SocketAddr) -> io::Result<bool> {
    let unspecified: SocketAddr = match address {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = match UdpSocket::bind(unspecified) {
        Ok(socket) => socket,
        Err(error) if is_address_family_unsupported(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    // Each system looks the route up on a datagram connect and fails it when none reaches the
    // address: Linux with ENETUNREACH or EADDRNOTAVAIL, XNU in `in_pcbladdr` (ENETUNREACH) and
    // `in6_selectsrc` (EHOSTUNREACH), and Winsock with WSAENETUNREACH.
    match socket.connect(address) {
        Ok(()) => Ok(true),
        Err(error) if is_no_route(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `error` is a connect's answer that no route reaches its address.
pub fn is_no_route(error: &io::Error) -> bool {
    NO_ROUTE_KINDS.contains(&error.kind())
}
