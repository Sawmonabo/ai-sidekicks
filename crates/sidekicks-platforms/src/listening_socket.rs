//! A listening TCP socket and its owner on this machine.

use std::io;
use std::net::SocketAddr;

use sidekicks_contracts::wire::integer::Port;
use tokio::net::TcpListener;

#[cfg(unix)]
use crate::posix::{
    error_codes::is_address_family_unsupported, loopback_listener::bind_ipv6_loopback,
};
#[cfg(target_os = "windows")]
use crate::windows::{
    error_codes::is_address_family_unsupported, loopback_listener::bind_ipv6_loopback,
};

/// A listening TCP socket and the process holding it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListeningSocket {
    /// The address and port it is bound to.
    pub address: SocketAddr,
    /// The process holding it.
    pub process_id: u32,
}

/// Reserve one localhost number on both loopbacks. IPv6 can be disabled.
/// Any conflict, including a wildcard holder, releases both addresses.
pub fn bind_localhost(port: Port) -> io::Result<(TcpListener, Option<TcpListener>)> {
    let ipv6 = match bind_ipv6_loopback(port.get()) {
        Ok(listener) => Some(listener),
        Err(error)
            if is_address_family_unsupported(&error)
                || error.kind() == io::ErrorKind::AddrNotAvailable =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let ipv4 = crate::bind_loopback_listener(port.get(), false)?;
    Ok((ipv4, ipv6))
}
