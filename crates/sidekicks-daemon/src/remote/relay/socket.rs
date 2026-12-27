//! Open exactly the negotiated socket. The account owns certificate validation. A
//! reconnect must negotiate again, even if this connection closed before its first frame.

use std::sync::Arc;
use std::time::Duration;

use rustls::ClientConfig;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::channel::CHANNEL_MESSAGE_BYTES;
use sidekicks_contracts::relay::forwarding::MAX_ENVELOPE_BYTES;
use sidekicks_contracts::relay::negotiation::{
    RELAY_SUBPROTOCOL, RELAY_TOKEN_SECONDS, RELAY_UPGRADE_SECONDS, RelayNegotiationResponse,
};
use sidekicks_contracts::wire::base64::Base64UrlText;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use url::Url;

use super::{RelayError, Target};
use crate::hosted_account::connect_relay;

pub(super) type Socket = WebSocketStream<TlsStream<TcpStream>>;

pub(super) async fn dial(
    issuer: &SiteOrigin,
    answer: &RelayNegotiationResponse,
    tls: Arc<ClientConfig>,
    requested: Instant,
    target: Target<'_>,
) -> Result<Socket, RelayError> {
    let endpoint = Url::parse(answer.relay_endpoint.as_str())?;
    let mut origin = endpoint.clone();
    if endpoint.scheme() != "wss"
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.fragment().is_some()
        || origin.set_scheme("https").is_err()
        || origin.origin().ascii_serialization() != issuer.as_str()
    {
        return Err(RelayError::Endpoint);
    }
    let mut request = endpoint.as_str().into_client_request()?;
    let encoded =
        Base64UrlText::<1, { usize::MAX }>::encode(answer.connection_token.as_str().as_bytes())
            .expect("a nonempty token has a nonempty encoding");
    let mut protocols =
        HeaderValue::from_str(&format!("{RELAY_SUBPROTOCOL}, {}", encoded.as_str()))?;
    protocols.set_sensitive(true);
    request
        .headers_mut()
        .insert(header::SEC_WEBSOCKET_PROTOCOL, protocols);

    // One outstanding message and room for the WebSocket header and any automatic pong.
    let limit = match target {
        Target::Listener { .. } => MAX_ENVELOPE_BYTES,
        Target::Machine(_) => CHANNEL_MESSAGE_BYTES,
    };
    let config = WebSocketConfig::default()
        .read_buffer_size(16 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * limit)
        .max_frame_size(Some(limit))
        .max_message_size(Some(limit));
    let upgrade = async {
        let secured = connect_relay(tls, &endpoint).await?;
        let (socket, response) = client_async_with_config(request, secured, Some(config)).await?;
        // The library accepts either offered value. Only the scheme may be echoed.
        let mut echoed = response
            .headers()
            .get_all(header::SEC_WEBSOCKET_PROTOCOL)
            .iter();
        if !echoed
            .next()
            .is_some_and(|value| value == RELAY_SUBPROTOCOL)
            || echoed.next().is_some()
        {
            return Err(RelayError::Protocol);
        }
        Ok(socket)
    };
    let expires = requested + Duration::from_secs(answer.ttl.get().min(RELAY_TOKEN_SECONDS));
    let deadline = expires.min(Instant::now() + Duration::from_secs(RELAY_UPGRADE_SECONDS));
    if Instant::now() >= deadline {
        return Err(RelayError::Expired);
    }
    timeout_at(deadline, upgrade).await?
}
