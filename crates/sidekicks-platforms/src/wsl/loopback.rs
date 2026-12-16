//! A raw connection from the Windows daemon to a server bound inside a distribution.
//! HTTP, TLS, credentials and request handling remain with the caller.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use tokio::net::TcpStream;

use super::{Operation, WslStream};
use crate::Spawner;

/// One local port. A missing IP tries the IPv6 and IPv4 loopbacks without consulting DNS.
#[derive(Serialize, Deserialize)]
pub struct Request {
    address: Option<IpAddr>,
    port: u16,
}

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
    let mut stream = super::open(spawner, place, &Request { address, port }).await?;
    stream.read_reply::<()>().await?;
    Ok(stream)
}

/// Relays bytes only after a loopback connection succeeded. A stream reset closes the socket.
pub async fn serve(arguments: serde_json::Value, mut stream: WslStream) -> io::Result<()> {
    let Request { address, port } = serde_json::from_value(arguments)?;
    let mut socket = match address {
        Some(address) if address.is_loopback() => TcpStream::connect((address, port)).await?,
        Some(_) => return Err(io::ErrorKind::InvalidInput.into()),
        None => {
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
