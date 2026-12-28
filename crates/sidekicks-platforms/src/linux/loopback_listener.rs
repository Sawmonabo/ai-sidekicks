//! Native loopback ownership and the effective networking mode of a WSL guest.

use std::io;
use std::net::Ipv4Addr;
use std::process::Stdio;
use std::time::Duration;

use tokio::net::TcpSocket;
use tokio::process::Command;

use crate::wsl::loopback::NetworkingMode;
use crate::{Spawner, start_child_tree};

/// Ask WSL init for this VM's mode. Files edited since boot need not match the live VM.
/// Return none for unsupported modes and fail on spawn, deadline or output errors.
pub(crate) async fn networking_mode(spawner: &Spawner) -> io::Result<Option<NetworkingMode>> {
    let mut child = spawner
        .run(|| {
            let mut command = Command::new("/bin/wslinfo");
            command
                .arg("--networking-mode")
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            start_child_tree(command, std::process::id())
        })
        .await??;
    let output = tokio::time::timeout(Duration::from_secs(1), child.wait_with_output(None, 64))
        .await
        .map_err(io::Error::from)
        .and_then(|result| result.map_err(io::Error::other));
    let output = match output {
        Ok(output) if output.status.success() => output,
        Ok(_) => return Ok(None),
        Err(error) => {
            child.end_tree().await?;
            return Err(error);
        }
    };
    Ok(match output.stdout.trim_ascii() {
        b"nat" => Some(NetworkingMode::Nat),
        b"mirrored" => Some(NetworkingMode::Mirrored),
        _ => None,
    })
}

/// Acquires a non-listening, exclusive bind on an alternate loopback address. A wildcard holder
/// overlaps either alternate address, while a listener on only one can coexist with the other.
/// Keep the guard until the main listener binds. Fails with `AddrInUse` when neither alternate
/// can be reserved or with the socket's other failure.
pub(crate) fn exclude_wildcard_holder(port: u16) -> io::Result<TcpSocket> {
    let guard = TcpSocket::new_v4()?;
    if let Err(error) = guard.bind((Ipv4Addr::new(127, 0, 0, 2), port).into()) {
        if !matches!(
            error.kind(),
            io::ErrorKind::AddrInUse | io::ErrorKind::AddrNotAvailable
        ) {
            return Err(error);
        }
        guard
            .bind((Ipv4Addr::new(127, 0, 0, 3), port).into())
            .map_err(|error| {
                if error.kind() == io::ErrorKind::AddrNotAvailable {
                    io::Error::new(io::ErrorKind::AddrInUse, error)
                } else {
                    error
                }
            })?;
    }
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
    async fn a_rebind_refuses_wildcard_ownership_and_allows_independent_listeners() {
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

        let other_ipv4 = TcpSocket::new_v4().expect("an independent IPv4 socket opens");
        other_ipv4
            .bind((Ipv4Addr::new(127, 0, 0, 2), port).into())
            .expect("an independent loopback address binds");
        let _other_ipv4 = other_ipv4
            .listen(1)
            .expect("the independent address listens");
        let rebound = bind_loopback_listener(port, true)
            .expect("the port reopens across the close with independent holders");
        assert_eq!(
            rebound
                .local_addr()
                .expect("the rebound address reads")
                .port(),
            port
        );
    }
}
