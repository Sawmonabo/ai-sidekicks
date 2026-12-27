//! Route the initial TLS flight by server name. Neither the issuer's connection
//! nor a browser accessing a shared port terminates TLS in this process.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::server::Acceptor;
use sidekicks_contracts::machine::zone::MachineZone;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::Result;
use crate::account::Sockets;
use crate::account_store::SharedAccountStore;
use crate::server::log_internal_failure;

/// Limit simultaneous front connections, including incomplete handshakes.
const MAX_CONNECTIONS: usize = 1024;
/// Bound fragmented handshakes without reserving the maximum for each connection.
const MAX_HELLO: usize = 64 * 1024;
/// Bound each wait for the initial handshake or internal connection.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// A failed connection affects only that client. Dropping the front closes all
/// outstanding connections. A listener or task failure reaches the host.
pub(super) async fn serve<S: SharedAccountStore>(
    listener: TcpListener,
    relay_host: String,
    caddy: SocketAddr,
    sockets: Sockets<S>,
) -> Result<()> {
    let relay_host: Arc<str> = relay_host.into();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = tasks.join_next() => {
                result?;
            }
            incoming = listener.accept(), if tasks.len() < MAX_CONNECTIONS => {
                let (client, peer) = incoming?;
                let host = Arc::clone(&relay_host);
                let sockets = sockets.clone();
                tasks.spawn(async move {
                    let _connection = route(client, peer, &host, caddy, &sockets).await;
                });
            }
        }
    }
}

/// Use the exact issuer or an exact machine zone. A missing name, another
/// domain or a disabled machine never falls through to the ordinary site.
async fn route<S: SharedAccountStore>(
    mut client: TcpStream,
    peer: SocketAddr,
    host: &str,
    caddy: SocketAddr,
    sockets: &Sockets<S>,
) -> Result<()> {
    let (name, first) = timeout(OPEN_TIMEOUT, hello(&mut client)).await??;
    if name.eq_ignore_ascii_case(host.strip_suffix('.').unwrap_or(host)) {
        let destination = client.local_addr()?;
        let mut backend = timeout(OPEN_TIMEOUT, async {
            let mut backend = TcpStream::connect(caddy).await?;
            let header = proxy_line(peer, destination);
            backend.write_all(header.as_bytes()).await?;
            backend.write_all(&first).await?;
            Ok::<_, io::Error>(backend)
        })
        .await??;
        copy_bidirectional(&mut client, &mut backend).await?;
    } else if let Some((label, port)) = MachineZone::split_port(&name, host) {
        match sockets.port_listener(label.to_owned()).await {
            Ok(Some(listener)) => listener.forward_port(port, first, client).await,
            Ok(None) => {}
            Err(error) => log_internal_failure(None, &error),
        }
    }
    Ok(())
}

/// Parse a copy and retain the exact bytes read from the socket, including any
/// records coalesced with the last fragment of the ClientHello.
async fn hello(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let mut acceptor = Acceptor::default();
    let mut original = Vec::new();
    let mut buffer = [0; 4096];
    while original.len() < MAX_HELLO {
        let available = buffer.len().min(MAX_HELLO - original.len());
        let n = client.read(&mut buffer[..available]).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        original.extend_from_slice(&buffer[..n]);
        let mut input = &buffer[..n];
        while !input.is_empty() {
            if acceptor.read_tls(&mut input)? == 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some(accepted) = acceptor.accept().map_err(|_| io::ErrorKind::InvalidData)? {
                let name = accepted
                    .client_hello()
                    .server_name()
                    .ok_or(io::ErrorKind::InvalidData)?
                    .to_ascii_lowercase();
                return Ok((name, original));
            }
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

/// Caddy's internal TLS listener consumes this PROXY v1 line before TLS. Never
/// take a client-supplied address or add a header to the machine's TLS stream.
fn proxy_line(peer: SocketAddr, destination: SocketAddr) -> String {
    let source = peer.ip().to_canonical();
    let target = destination.ip().to_canonical();
    let family = if source.is_ipv4() { "TCP4" } else { "TCP6" };
    format!(
        "PROXY {family} {source} {target} {} {}\r\n",
        peer.port(),
        destination.port()
    )
}
