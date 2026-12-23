//! HTTP over a distribution stream. The Windows client keeps the request authority, token,
//! TLS verification and stream bounds. The guest only connects to its own loopback socket.

use std::error::Error;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use http::header::{HOST, USER_AGENT};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper_util::rt::TokioIo;
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::{Spawner, wsl::loopback};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_util::task::AbortOnDropHandle;
use url::Position;

use crate::oauth::address::literal_ip;

type TransportError = Box<dyn Error + Send + Sync>;

/// Sends one request to a loopback address using the original host for TLS and HTTP.
pub(super) async fn send(
    mut request: reqwest::Request,
    spawner: &Spawner,
    place: &WslPlace,
) -> Result<reqwest::Response, TransportError> {
    let address = request.url();
    let port = address
        .port_or_known_default()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let ip = literal_ip(address).map(|address| address.to_canonical());
    let name = match ip {
        Some(address) => ServerName::IpAddress(address.into()),
        None => ServerName::try_from(
            address
                .host_str()
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
                .to_owned(),
        )?,
    };
    let https = address.scheme() == "https";
    let authority =
        http::HeaderValue::from_str(&address[Position::BeforeHost..Position::AfterPort])?;
    let path = address[Position::BeforePath..Position::AfterQuery].parse()?;
    request.headers_mut().entry(HOST).or_insert(authority);
    request
        .headers_mut()
        .entry(USER_AGENT)
        .or_insert(sidekicks_std::outbound_http::user_agent().parse()?);
    let mut request = http::Request::<reqwest::Body>::try_from(request)?;
    *request.uri_mut() = path;
    let stream = loopback::open(spawner, place, ip, port).await?;
    if https {
        let connector = sidekicks_std::tls::connector().await?;
        exchange(connector.connect(name, stream).await?, request).await
    } else {
        exchange(stream, request).await
    }
}

async fn exchange(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    request: http::Request<reqwest::Body>,
) -> Result<reqwest::Response, TransportError> {
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let connection = AbortOnDropHandle::new(tokio::spawn(connection));
    let reply = sender.send_request(request).await?;
    Ok(reply
        .map(|inner| {
            reqwest::Body::wrap(StreamBody {
                inner,
                _connection: connection,
            })
        })
        .into())
}

// Canceling a request or dropping a long-lived event stream must close its guest socket too.
struct StreamBody {
    inner: Incoming,
    _connection: AbortOnDropHandle<Result<(), hyper::Error>>,
}

impl Body for StreamBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        Pin::new(&mut self.inner).poll_frame(context)
    }
}
