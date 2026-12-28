//! A raw connection from the Windows daemon to a server bound inside a distribution.
//! HTTP, TLS, credentials and request handling remain with the caller.

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::channel::StreamKind;
use super::{Operation, WslStream};
use crate::Spawner;

/// A running guest's networking mode for which Windows can verify a direct route.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum NetworkingMode {
    /// WSL carries connections through a relay listening on Windows.
    Nat,
    /// The VM shares loopback with Windows, except where listeners conflict.
    Mirrored,
}

impl NetworkingMode {
    /// Query the current guest only. An unavailable reading requires a dedicated forward.
    pub async fn guest(spawner: &Spawner) -> Option<Self> {
        #[cfg(target_os = "linux")]
        match crate::linux::loopback_listener::networking_mode(spawner).await {
            Ok(mode) => mode,
            Err(error) => {
                tracing::debug!(
                    error = &error as &dyn std::error::Error,
                    "Could not confirm WSL's networking mode"
                );
                None
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = spawner;
            None
        }
    }
}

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

/// A Windows relay is a route to a guest, never an independent native dev server.
/// Only identify it from the same pinned process used by listener discovery.
pub fn is_relay(process: &crate::PinnedProcess) -> io::Result<bool> {
    #[cfg(windows)]
    {
        let path = crate::read_program_path(process)?.ok_or(io::ErrorKind::NotConnected)?;
        Ok(crate::windows::listening_sockets::is_relay(&path))
    }
    #[cfg(not(windows))]
    {
        let _ = process;
        Ok(false)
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
    /// A shared port admits only the standard loopback address of its family. Discovery
    /// resolves wildcard binds before this check. Preview's wider local set stays separate.
    pub fn shared_address(address: SocketAddr) -> bool {
        address.port() != 0 && address == SocketAddr::new(localhost(address.ip()), address.port())
    }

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

    /// Only a free address or this listener's existing direct route can use WSL's
    /// route. A fallback must leave every live page's address alone.
    pub async fn reserve_forward(
        self,
        occupied: &HashSet<SocketAddr>,
        mode: Option<NetworkingMode>,
        rechecking_direct: bool,
    ) -> io::Result<Option<tokio::net::TcpListener>> {
        #[cfg(windows)]
        let reservation = crate::windows::loopback_listener::reserve_forward(
            self.loopback(),
            occupied,
            mode.filter(|_| self.address.ip().is_loopback()),
            rechecking_direct,
        );
        #[cfg(not(windows))]
        let reservation = {
            let _ = (occupied, mode, rechecking_direct);
            std::future::ready(Err(io::ErrorKind::Unsupported.into()))
        };
        reservation.await
    }

    /// Do not boot a distribution. An active connection keeps it running.
    pub async fn connect(self, spawner: &Spawner, place: &WslPlace) -> io::Result<WslStream> {
        let channel =
            super::client::live_channel(spawner, place).ok_or(io::ErrorKind::NotConnected)?;
        let stream = channel
            .open(&Request(Target::Listener(self)), StreamKind::Foreground)
            .await?;
        connected(stream).await
    }

    /// Keep an approved listener's current guest busy between connections without
    /// dialing the listener. Dropping this future releases the guest request.
    pub async fn hold(
        self,
        spawner: &Spawner,
        place: &WslPlace,
        ended: &CancellationToken,
    ) -> io::Result<()> {
        let channel =
            super::client::live_channel(spawner, place).ok_or(io::ErrorKind::NotConnected)?;
        if ended.is_cancelled() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        let mut stream = tokio::time::timeout(super::CALL_DEADLINE, async {
            let mut stream = channel
                .open(&Request(Target::Hold(self)), StreamKind::Observer)
                .await?;
            stream.read_reply::<()>().await?;
            Ok::<_, io::Error>(stream)
        })
        .await??;
        wait_for_release(&mut stream).await?;
        Err(io::ErrorKind::NotConnected.into())
    }

    #[cfg(any(target_os = "linux", windows))]
    async fn verify(self) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            let process = crate::pin_process_for_inspection(self.process)?
                .ok_or(io::ErrorKind::NotConnected)?;
            let addresses = if self.address.ip().is_loopback() {
                ListenerAddresses::default()
            } else {
                ListenerAddresses::guest()?
            };
            #[cfg(target_os = "linux")]
            let listeners = crate::linux::listening_sockets::listeners_for(Some(self.process))?;
            #[cfg(windows)]
            let listeners = crate::read_listening_sockets()?;
            if !self.is_valid()
                || is_relay(&process)?
                || !listeners.iter().any(|socket| {
                    socket.process_id == self.process
                        && addresses.resolve(socket.address) == Some(self.address)
                })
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
        #[cfg(any(target_os = "linux", windows))]
        {
            self.verify().await?;
            let socket = TcpStream::connect(self.address).await?;
            self.verify().await?;
            Ok(socket)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// Connect only to the selected native listener. A mirrored guest or relay taking the
    /// same port after discovery cannot receive the payload meant for a Windows process.
    pub async fn connect_native(self) -> io::Result<TcpStream> {
        if !Self::shared_address(self.address) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.accept().await
    }
}

#[derive(Serialize, Deserialize)]
enum Target {
    Loopback { address: Option<IpAddr>, port: u16 },
    Listener(Endpoint),
    Hold(Endpoint),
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

// A hold carries no payload in either direction after its acknowledgment.
async fn wait_for_release(stream: &mut WslStream) -> io::Result<()> {
    if stream.read(&mut [0]).await? != 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

/// Relays bytes only after a local connection succeeded. A stream reset closes the socket.
pub async fn serve(arguments: serde_json::Value, mut stream: WslStream) -> io::Result<()> {
    let Request(target) = serde_json::from_value(arguments)?;
    let mut socket = match target {
        Target::Listener(endpoint) => endpoint.accept().await?,
        Target::Hold(endpoint) => {
            #[cfg(not(any(target_os = "linux", windows)))]
            {
                let _ = endpoint;
                return Err(io::ErrorKind::Unsupported.into());
            }
            #[cfg(any(target_os = "linux", windows))]
            {
                endpoint.verify().await?;
                // This observer counts only after verifying the selected listener.
                let _hold = super::hold_guest_request();
                stream.reply(&()).await?;
                return wait_for_release(&mut stream).await;
            }
        }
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
