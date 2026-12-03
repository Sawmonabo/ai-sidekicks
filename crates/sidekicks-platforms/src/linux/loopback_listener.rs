//! The Linux loopback retry through an IPv4-mapped address.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV6};
use std::os::fd::AsRawFd as _;

use tokio::net::{TcpListener, TcpSocket};

/// Rebinds IPv4 loopback across closing connections while refusing IPv4 and dual-stack wildcard
/// holders. Returns `None` when the kernel has no IPv6 sockets, so a plain IPv4 bind suffices.
/// Fails when the port is held or the socket cannot be configured, bound or put into listen mode.
pub(crate) fn rebind_mapped(port: u16, backlog: u32) -> io::Result<Option<TcpListener>> {
    let Some(socket) = open_ipv6_socket()? else {
        return Ok(None);
    };
    set_ipv6_only(&socket, false)?;
    socket.set_reuseaddr(true)?;
    // A plain AF_INET bind can pass a dual-stack wildcard that is bound but not listening.
    socket.bind(SocketAddrV6::new(Ipv4Addr::LOCALHOST.to_ipv6_mapped(), port, 0, 0).into())?;
    socket.listen(backlog).map(Some)
}

fn open_ipv6_socket() -> io::Result<Option<TcpSocket>> {
    match TcpSocket::new_v6() {
        Ok(socket) => Ok(Some(socket)),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn set_ipv6_only(socket: &TcpSocket, is_ipv6_only: bool) -> io::Result<()> {
    let value = libc::c_int::from(is_ipv6_only);
    let size = libc::socklen_t::try_from(size_of_val(&value)).expect("the option length fits");
    // SAFETY: the descriptor is the open socket and the option points to a live c_int.
    let result = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IPV6,
            libc::IPV6_V6ONLY,
            (&raw const value).cast(),
            size,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV6};
    use std::time::Duration;

    use tokio::net::{TcpSocket, TcpStream};
    use tokio::time::timeout;

    use super::{open_ipv6_socket, set_ipv6_only};
    use crate::bind_loopback_listener;

    #[tokio::test]
    async fn an_ipv4_rebind_refuses_a_dual_stack_wildcard_but_allows_an_ipv6_only_socket() {
        let Some(dual_stack) = open_ipv6_socket().expect("opening an IPv6 socket answers") else {
            return;
        };
        let bind_wildcard = |socket: TcpSocket, is_ipv6_only| {
            set_ipv6_only(&socket, is_ipv6_only).expect("the socket's address family is set");
            socket
                .set_reuseaddr(true)
                .expect("the wildcard allows reuse");
            socket
                .bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0).into())
                .expect("the wildcard binds");
            let port = socket.local_addr().expect("the socket has a port").port();
            (socket, port)
        };
        let (wildcard, port) = bind_wildcard(dual_stack, false);

        let error =
            bind_loopback_listener(port, true).expect_err("the dual-stack wildcard keeps the port");

        assert_eq!(error.kind(), ErrorKind::AddrInUse);
        drop(
            wildcard
                .listen(1)
                .expect("the original holder still listens"),
        );

        let ipv6 = TcpSocket::new_v6().expect("the IPv6 socket opens");
        let (ipv6, port) = bind_wildcard(ipv6, true);
        let ipv6 = ipv6.listen(1).expect("the IPv6-only holder listens");
        let ipv4 = bind_loopback_listener(port, true).expect("IPv4 loopback can share that port");
        let ipv4_peer = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("IPv4 loopback reaches the rebound listener");
        let (accepted, _) = timeout(Duration::from_secs(5), ipv4.accept())
            .await
            .expect("the connection reaches the IPv4 listener in time")
            .expect("the IPv4 listener accepts the connection");
        assert_eq!(
            accepted.peer_addr().expect("the peer is known").port(),
            ipv4_peer
                .local_addr()
                .expect("the client has a port")
                .port()
        );
        drop(ipv6);
    }
}
