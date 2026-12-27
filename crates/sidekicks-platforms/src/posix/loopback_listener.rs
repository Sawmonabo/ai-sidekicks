//! The loopback TCP listener on macOS and Linux that keeps its port from one start to the next.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use tokio::net::{TcpListener, TcpSocket};

/// How many connections the listener queues before it accepts them, as Tokio's own bind does.
const LISTEN_BACKLOG: u32 = 1024;

/// Whether reusing a closing port needs a separate connection probe. Linux excludes wildcard
/// holders with an exclusive bind on another loopback address.
pub const NEEDS_LOOPBACK_HOLDER_PROBE: bool = cfg!(target_os = "macos");

/// A listener on `127.0.0.1:<port>`, `0` for a port the system picks. Bound without reusing the
/// address, the system refuses the bind wherever any socket holds the port, a wildcard holder
/// among them; with `passes_closing_connections` it reuses the address, which passes the port's
/// own closing connections and on macOS also shares the port of a wildcard holder of the same
/// user, which Linux refuses. The address is reused from the bind on in every case, before
/// `listen`: on Linux the listener's connections, and their closing connections, carry the option,
/// and a later bind that reuses the address passes them only then. Runs inside a tokio runtime.
/// Fails with `AddrInUse` where the port is held, and with the bind's error otherwise.
pub fn bind_loopback_listener(
    port: u16,
    passes_closing_connections: bool,
) -> io::Result<TcpListener> {
    // On mirrored WSL, a port the kernel picks at bind can be busy on the host at
    // listen. Ask for another ephemeral port without retrying a specific port.
    let mut attempts = if port == 0 { 12 } else { 1 };
    loop {
        match listen(port, passes_closing_connections) {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse && attempts > 1 => {
                attempts -= 1;
            }
            result => return result,
        }
    }
}

fn listen(port: u16, passes_closing_connections: bool) -> io::Result<TcpListener> {
    #[cfg(target_os = "linux")]
    let _wildcard_guard = if passes_closing_connections {
        Some(crate::linux::loopback_listener::exclude_wildcard_holder(
            port,
        )?)
    } else {
        None
    };
    bind(
        TcpSocket::new_v4()?,
        (Ipv4Addr::LOCALHOST, port).into(),
        passes_closing_connections,
    )
}

/// Reserve the IPv6 loopback address exclusively at the same number as IPv4.
pub(crate) fn bind_ipv6_loopback(port: u16) -> io::Result<TcpListener> {
    bind(
        TcpSocket::new_v6()?,
        (Ipv6Addr::LOCALHOST, port).into(),
        false,
    )
}

fn bind(
    socket: TcpSocket,
    address: SocketAddr,
    passes_closing_connections: bool,
) -> io::Result<TcpListener> {
    socket.set_reuseaddr(passes_closing_connections)?;
    socket.bind(address)?;
    if !passes_closing_connections {
        socket.set_reuseaddr(true)?;
    }
    socket.listen(LISTEN_BACKLOG)
}
