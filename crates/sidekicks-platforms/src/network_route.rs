//! Whether this machine has a route to an address, asked of the system's route table, and which
//! failures mean it has none.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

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

/// Interface notifications for systems without a native path monitor.
#[cfg(not(target_os = "macos"))]
pub(crate) struct NetworkEvents(netwatcher::AsyncWatch);

#[cfg(not(target_os = "macos"))]
impl NetworkEvents {
    /// Open the system's interface feed, propagating registration failures.
    pub(crate) fn new() -> io::Result<Self> {
        address_watch().map(Self)
    }

    /// Get the current interfaces or wait for an update. This source cannot fail after opening.
    pub(crate) async fn next(&mut self) -> io::Result<netwatcher::Update> {
        Ok(self.0.changed().await)
    }
}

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

/// Waits for a non-local address without opening a network service or testing connectivity.
/// An existing address returns at once. Dropping the future releases the system watch.
pub async fn wait_for_network_address() -> io::Result<()> {
    let mut watch = address_watch()?;
    loop {
        let update = watch.changed().await;
        if usable_addresses(update.interfaces.into_values())
            .next()
            .is_some()
        {
            return Ok(());
        }
    }
}

fn address_watch() -> io::Result<netwatcher::AsyncWatch> {
    netwatcher::watch_interfaces_async::<netwatcher::async_adapter::Tokio>()
        .map_err(io::Error::other)
}

/// Interface addresses in canonical IP form, with the corresponding network prefixes.
pub(crate) fn usable_addresses(
    interfaces: impl IntoIterator<Item = netwatcher::Interface>,
) -> impl Iterator<Item = netwatcher::IpRecord> {
    interfaces
        .into_iter()
        .flat_map(|interface| interface.ips)
        .filter_map(|mut record| {
            let ip = record.ip.to_canonical();
            if record.ip != ip {
                // An IPv4-mapped IPv6 address loses the 96-bit mapping prefix.
                record.ip = ip;
                record.prefix_len = record.prefix_len.saturating_sub(96);
            }
            usable(ip).then_some(record)
        })
}

/// A unicast address that can identify a local interface outside loopback.
pub(crate) fn usable(ip: IpAddr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(address) => !address.is_link_local() && !address.is_broadcast(),
            IpAddr::V6(address) => !address.is_unicast_link_local(),
        }
}

/// Addresses actually assigned to this machine, using the network watch's own source.
pub(crate) fn interface_addresses() -> io::Result<std::collections::HashSet<IpAddr>> {
    let interfaces = netwatcher::list_interfaces().map_err(io::Error::other)?;
    Ok(usable_addresses(interfaces.into_values())
        .map(|record| record.ip)
        .collect())
}
