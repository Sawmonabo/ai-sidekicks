//! A raw connection from the Windows daemon to a server bound inside a distribution.
//! HTTP, TLS, credentials and request handling remain with the caller.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use tokio::net::TcpStream;

use super::{Operation, WslStream};
use crate::Spawner;

/// Native discovery is limited to loopback. Only the guest can additionally
/// admit a socket bound to an actual interface of that distribution.
#[derive(Default)]
pub struct ListenerAddresses(HashSet<IpAddr>);

impl ListenerAddresses {
    /// Read once per guest scan. Never treat a supplied destination as a guest address.
    pub fn guest() -> io::Result<Self> {
        Ok(Self(crate::network_route::interface_addresses()?))
    }

    /// Map wildcard binds to the loopback of their family. Reject addresses
    /// that do not belong to this host, even when nonlocal binds are enabled.
    pub fn resolve(&self, bound: SocketAddr) -> Option<SocketAddr> {
        let ip = bound.ip().to_canonical();
        let local = if ip.is_unspecified() {
            localhost(ip)
        } else if ip.is_loopback() || self.0.contains(&ip) {
            ip
        } else {
            return None;
        };
        Some(SocketAddr::new(local, bound.port()))
    }
}

fn localhost(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    }
}

/// The exact user-owned listener selected by discovery in one place.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    /// Address to dial on the listening machine.
    pub address: SocketAddr,
    /// The process holding the socket there.
    pub process: u32,
    /// The start reading used to reject a reused process id.
    pub started: u64,
}

impl Endpoint {
    /// Only canonical local destinations and an identified process can be forwarded.
    pub fn is_valid(self) -> bool {
        let ip = self.address.ip();
        self.process != 0
            && self.address.port() != 0
            && ip == ip.to_canonical()
            && (ip.is_loopback() || crate::network_route::usable(ip))
    }

    /// The preferred Windows loopback address, never a guest interface address.
    pub fn loopback(self) -> SocketAddr {
        if self.address.ip().is_loopback() {
            self.address
        } else {
            SocketAddr::new(localhost(self.address.ip()), self.address.port())
        }
    }

    /// Only a guest loopback socket can use WSL's own relay. A guest-only
    /// interface always requires a distinct Windows listener.
    pub async fn reserve_forward(
        self,
        occupied: bool,
    ) -> io::Result<Option<tokio::net::TcpListener>> {
        #[cfg(windows)]
        {
            crate::windows::loopback_listener::reserve_forward(
                self.loopback(),
                !occupied && self.address.ip().is_loopback(),
            )
            .await
        }
        #[cfg(not(windows))]
        {
            let _ = occupied;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// Open an existing guest's selected listener without booting it on a local connect.
    pub async fn connect(self, spawner: &Spawner, place: &WslPlace) -> io::Result<WslStream> {
        let stream = super::observe(spawner, place, &Request(Target::Listener(self)))
            .await?
            .ok_or(io::ErrorKind::NotConnected)?;
        connected(stream).await
    }

    #[cfg(target_os = "linux")]
    async fn verify(self) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            let process = crate::pin_process_for_inspection(self.process)?
                .ok_or(io::ErrorKind::NotConnected)?;
            let addresses = if self.address.ip().is_loopback() {
                ListenerAddresses::default()
            } else {
                ListenerAddresses::guest()?
            };
            if !self.is_valid()
                || !crate::linux::listening_sockets::listeners_for(Some(self.process))?
                    .iter()
                    .any(|socket| addresses.resolve(socket.address) == Some(self.address))
                || process
                    .record()?
                    .is_none_or(|record| record.start() != self.started)
            {
                return Err(io::ErrorKind::NotConnected.into());
            }
            Ok(())
        })
        .await?
    }

    async fn accept(self) -> io::Result<TcpStream> {
        #[cfg(target_os = "linux")]
        {
            self.verify().await?;
            let socket = TcpStream::connect(self.address).await?;
            self.verify().await?;
            Ok(socket)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Target {
    Loopback { address: Option<IpAddr>, port: u16 },
    Listener(Endpoint),
}

/// A local port selected by a caller or a guest listener selected by discovery.
#[derive(Serialize, Deserialize)]
pub struct Request(Target);

impl Operation for Request {
    const SERVICE: &'static str = "loopback";
}

/// Connects to one guest loopback socket. The returned stream owns the connection.
pub async fn open(
    spawner: &Spawner,
    place: &WslPlace,
    address: Option<IpAddr>,
    port: u16,
) -> io::Result<WslStream> {
    let stream = super::open(spawner, place, &Request(Target::Loopback { address, port })).await?;
    connected(stream).await
}

async fn connected(mut stream: WslStream) -> io::Result<WslStream> {
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        stream.read_reply::<()>(),
    )
    .await??;
    Ok(stream)
}

/// Relays bytes only after a local connection succeeded. A stream reset closes the socket.
pub async fn serve(arguments: serde_json::Value, mut stream: WslStream) -> io::Result<()> {
    let Request(target) = serde_json::from_value(arguments)?;
    let mut socket = match target {
        Target::Listener(endpoint) => endpoint.accept().await?,
        Target::Loopback {
            address: Some(address),
            port,
        } if address.is_loopback() => TcpStream::connect((address, port)).await?,
        Target::Loopback {
            address: Some(_), ..
        } => return Err(io::ErrorKind::InvalidInput.into()),
        Target::Loopback {
            address: None,
            port,
        } => {
            TcpStream::connect(
                &[
                    SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
                    SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                ][..],
            )
            .await?
        }
    };
    stream.reply(&()).await?;
    tokio::io::copy_bidirectional(&mut stream, &mut socket).await?;
    Ok(())
}
