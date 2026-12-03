//! A native wildcard-port check for the Linux IPv4 loopback listener's retry.

use std::io;
use std::net::Ipv4Addr;

use tokio::net::TcpSocket;

/// Acquires an exclusive, non-listening bind on a second address in the loopback range. A
/// wildcard holder overlaps both addresses, but connections closing on 127.0.0.1 do not overlap
/// this bind. Keep the guard until the main listener has bound and is listening. Fails with
/// `AddrInUse` for an occupied guard address or if the system does not support that local address.
pub(crate) fn exclude_wildcard_holder(port: u16) -> io::Result<TcpSocket> {
    let guard = TcpSocket::new_v4()?;
    guard
        .bind((Ipv4Addr::new(127, 0, 0, 2), port).into())
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AddrNotAvailable {
                io::Error::new(io::ErrorKind::AddrInUse, error)
            } else {
                error
            }
        })?;
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV6};
    use std::os::fd::AsRawFd as _;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpSocket, TcpStream};
    use tokio::time::timeout;

    use crate::bind_loopback_listener;

    fn set_ipv6_only(socket: &TcpSocket, is_ipv6_only: bool) {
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
        assert_eq!(result, 0, "the socket's address family is set");
    }

    #[tokio::test]
    async fn an_ipv4_rebind_refuses_a_dual_stack_wildcard_but_allows_an_ipv6_only_socket() {
        let dual_stack = match TcpSocket::new_v6() {
            Ok(socket) => socket,
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT)
                ) =>
            {
                return;
            }
            Err(error) => panic!("the IPv6 socket could not open: {error}"),
        };
        let bind_wildcard = |socket: TcpSocket, is_ipv6_only| {
            set_ipv6_only(&socket, is_ipv6_only);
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
        drop(wildcard);

        let ipv6 = TcpSocket::new_v6().expect("the IPv6 socket opens");
        let (_ipv6, port) = bind_wildcard(ipv6, true);
        let ipv4 = bind_loopback_listener(port, false).expect("IPv4 loopback can share that port");
        let mut ipv4_peer = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("IPv4 loopback reaches the listener");
        let (mut accepted, _) = timeout(Duration::from_secs(5), ipv4.accept())
            .await
            .expect("the connection reaches the IPv4 listener in time")
            .expect("the IPv4 listener accepts the connection");
        drop(ipv4);
        timeout(Duration::from_secs(5), async {
            accepted.shutdown().await.expect("the server closes first");
            assert_eq!(ipv4_peer.read(&mut [0]).await.expect("client EOF reads"), 0);
            ipv4_peer.shutdown().await.expect("the client closes too");
            assert_eq!(accepted.read(&mut [0]).await.expect("server EOF reads"), 0);
        })
        .await
        .expect("both sides observe the close");
        drop((accepted, ipv4_peer));

        let rebound =
            bind_loopback_listener(port, true).expect("the port reopens across the close");
        assert_eq!(
            rebound
                .local_addr()
                .expect("the rebound address reads")
                .port(),
            port
        );
    }
}
