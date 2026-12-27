//! One wildcard socket per available address family. Keep the packet's actual local address
//! on the way in and select the ICE source explicitly on the way out.

use std::future::pending;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use quinn_udp::{RecvMeta, Transmit, UdpSocketState};
use socket2::{Domain, Socket, Type};
use tokio::io::Interest;
use tokio::net::UdpSocket;

struct Family {
    socket: UdpSocket,
    state: UdpSocketState,
    port: u16,
}

/// Both families share one receive buffer, even when the system batches datagrams.
pub(super) struct Sockets {
    v4: Option<Family>,
    v6: Option<Family>,
    buffer: Box<[u8]>,
    received: RecvMeta,
    offset: usize,
}

/// A single datagram, with its destination recovered from packet metadata.
pub(super) struct Datagram<'a> {
    pub(super) local: SocketAddr,
    pub(super) remote: SocketAddr,
    pub(super) data: &'a [u8],
}

impl Sockets {
    /// A machine with only one usable address family can still make a direct connection.
    /// Fail when neither bind succeeds.
    pub(super) fn bind() -> io::Result<Self> {
        let v4 = Family::bind(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let v6 = Family::bind(IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        let (v4, v6) = match (v4, v6) {
            (Ok(v4), Ok(v6)) => (Some(v4), Some(v6)),
            (Ok(v4), Err(_)) => (Some(v4), None),
            (Err(_), Ok(v6)) => (None, Some(v6)),
            (Err(error), Err(_)) => return Err(error),
        };
        Ok(Self {
            v4,
            v6,
            buffer: vec![0; 65_536].into_boxed_slice(),
            received: RecvMeta::default(),
            offset: 0,
        })
    }

    /// Attach this peer's port to a local address, if its family is available.
    pub(super) fn address(&self, ip: IpAddr) -> Option<SocketAddr> {
        self.family(ip)
            .map(|family| SocketAddr::new(ip, family.port))
    }

    /// Send one datagram without queueing or blocking the peer. Return the OS error on refusal.
    pub(super) fn send(
        &self,
        source: Option<IpAddr>,
        destination: SocketAddr,
        contents: &[u8],
    ) -> io::Result<()> {
        let family = self
            .family(destination.ip())
            .ok_or(io::ErrorKind::AddrNotAvailable)?;
        family.state.try_send(
            (&family.socket).into(),
            &Transmit {
                destination,
                contents,
                src_ip: source,
                segment_size: None,
                ecn: None,
            },
        )
    }

    /// Read one complete datagram. A canceled wait consumes no packet.
    pub(super) async fn receive(&mut self) -> io::Result<Datagram<'_>> {
        loop {
            if self.offset >= self.received.len {
                let family = tokio::select! {
                    ready = readable(self.v4.as_ref()) => ready?,
                    ready = readable(self.v6.as_ref()) => ready?,
                };
                let mut meta = [RecvMeta::default()];
                let result = family.socket.try_io(Interest::READABLE, || {
                    family.state.recv(
                        (&family.socket).into(),
                        &mut [IoSliceMut::new(&mut self.buffer)],
                        &mut meta,
                    )
                });
                match result {
                    Ok(0) => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionRefused
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                    Ok(_) => {}
                }
                if meta[0].len > self.buffer.len()
                    || meta[0].stride == 0
                    || meta[0].dst_ip.is_none()
                {
                    continue;
                }
                self.received = meta[0];
                self.offset = 0;
            }
            let start = self.offset;
            self.offset = (start + self.received.stride).min(self.received.len);
            let Some(local) = self.received.dst_ip.and_then(|ip| self.address(ip)) else {
                continue;
            };
            return Ok(Datagram {
                local,
                remote: self.received.addr,
                data: &self.buffer[start..self.offset],
            });
        }
    }

    fn family(&self, ip: IpAddr) -> Option<&Family> {
        if ip.is_ipv4() {
            self.v4.as_ref()
        } else {
            self.v6.as_ref()
        }
    }
}

impl Family {
    fn bind(ip: IpAddr) -> io::Result<Self> {
        let address = SocketAddr::new(ip, 0);
        let socket = Socket::new(Domain::for_address(address), Type::DGRAM, None)?;
        if ip.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.bind(&address.into())?;
        socket.set_nonblocking(true)?;
        let state = UdpSocketState::new((&socket).into())?;
        let socket = UdpSocket::from_std(socket.into())?;
        let port = socket.local_addr()?.port();
        Ok(Self {
            socket,
            state,
            port,
        })
    }
}

async fn readable(family: Option<&Family>) -> io::Result<&Family> {
    let Some(family) = family else {
        return pending().await;
    };
    family.socket.readable().await?;
    Ok(family)
}
