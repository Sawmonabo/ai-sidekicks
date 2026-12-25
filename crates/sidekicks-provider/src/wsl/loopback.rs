//! The provider's authenticated endpoints on the Windows daemon, reachable on guest
//! loopback while their owner lives. A guest never names a host address or port.

use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{Spawner, bind_loopback_listener};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncReadExt as _, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_util::task::AbortOnDropHandle;

use super::{GuestTarget, Request, wait_for_end};

// Each live endpoint has one accept waiting, and only active copies use more streams.
const MAX_CONNECTIONS: usize = 64;
static LISTENERS: LazyLock<Mutex<HashMap<u16, Weak<TcpListener>>>> = LazyLock::new(Mutex::default);

/// Keeps the Linux listener and all its copies alive until the owning service or process ends.
pub struct ProviderLoopback {
    port: u16,
    _connections: AbortOnDropHandle<()>,
}

impl ProviderLoopback {
    /// Forwards one of the daemon's own authenticated provider listeners. The daemon chooses
    /// the destination port. Both endpoints are restricted to IPv4 loopback.
    pub async fn open(spawner: &Spawner, place: &WslPlace, host_port: u16) -> io::Result<Self> {
        // The provider has already selected this server. Its endpoints
        // cannot reopen it or send a retired port to a new server.
        let ended = wsl::server_disconnect(spawner, place).ok_or(io::ErrorKind::NotConnected)?;
        let listen = async {
            let mut lease = GuestTarget::Running(place)
                .open(spawner, &Request::Listen)
                .await?;
            let port = lease.read_reply().await?;
            Ok::<_, io::Error>((lease, port))
        };
        let (lease, port) = tokio::select! {
            biased;
            () = ended.cancelled() => return Err(io::ErrorKind::NotConnected.into()),
            result = tokio::time::timeout(Duration::from_secs(30), listen) => result??,
        };
        let spawner = spawner.clone();
        let place = place.clone();
        let connections = tokio::spawn(async move {
            tokio::select! {
                biased;
                () = ended.cancelled() => {}
                result = carry(&spawner, &place, port, host_port, lease) => {
                    if let Err(error) = result {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a provider's distribution listener ended"
                        );
                    }
                }
            }
        });
        Ok(Self {
            port,
            _connections: AbortOnDropHandle::new(connections),
        })
    }

    /// The port a provider in the distribution connects to on loopback.
    pub fn port(&self) -> u16 {
        self.port
    }
}

async fn carry(
    spawner: &Spawner,
    place: &WslPlace,
    port: u16,
    host_port: u16,
    mut lease: WslStream,
) -> io::Result<()> {
    let mut copies = JoinSet::new();
    loop {
        let opening = async {
            let mut stream = GuestTarget::Running(place)
                .open(spawner, &Request::Accept { port })
                .await?;
            stream.read_reply::<()>().await?;
            Ok::<_, io::Error>(stream)
        };
        tokio::pin!(opening);
        let mut guest = loop {
            tokio::select! {
                biased;
                ended = lease.read_u8() => return ended.map(|_| ()),
                stream = &mut opening, if copies.len() < MAX_CONNECTIONS => break stream?,
                Some(result) = copies.join_next(), if !copies.is_empty() => match result {
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a provider loopback connection closed"
                    ),
                    Err(error) => return Err(io::Error::other(error)),
                }
            }
        };
        copies.spawn(async move {
            let mut host = TcpStream::connect((Ipv4Addr::LOCALHOST, host_port)).await?;
            copy_bidirectional(&mut guest, &mut host).await
        });
    }
}

struct ListenerLease(u16);

impl Drop for ListenerLease {
    fn drop(&mut self) {
        lock(&LISTENERS).remove(&self.0);
    }
}

pub(super) async fn listen(mut stream: WslStream) -> io::Result<()> {
    let listener = Arc::new(bind_loopback_listener(0, false)?);
    let port = listener.local_addr()?.port();
    lock(&LISTENERS).insert(port, Arc::downgrade(&listener));
    let _lease = ListenerLease(port);
    stream.reply(&port).await?;
    wait_for_end(&mut stream).await
}

pub(super) async fn accept(mut stream: WslStream, port: u16) -> io::Result<()> {
    let listener = lock(&LISTENERS)
        .get(&port)
        .and_then(Weak::upgrade)
        .ok_or(io::ErrorKind::NotConnected)?;
    let mut guest = tokio::select! {
        connection = listener.accept() => connection?.0,
        closed = wait_for_end(&mut stream) => return closed,
    };
    drop(listener);
    stream.reply(&()).await?;
    copy_bidirectional(&mut stream, &mut guest).await?;
    Ok(())
}
