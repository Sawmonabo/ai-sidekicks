//! A connection's bearer is read only here. Transport errors carry no request or headers
//! beyond this module.

use rustls::ClientConfig;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use rustls_platform_verifier::{BuilderVerifierExt, Verifier};
use std::path::Path;
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio::sync::OnceCell;
use tokio_tungstenite::tungstenite::{
    Error, client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};
use zeroize::Zeroizing;

use super::{Connection, Failure};

pub(super) type Speech = WebSocketStream<MaybeTlsStream<TcpStream>>;
const ENDPOINT: &str = "wss://api.anthropic.com/api/ws/speech_to_text/voice_stream";
static TLS: OnceCell<Arc<ClientConfig>> = OnceCell::const_new();

pub(super) enum Failed {
    SignIn,
    Refused,
    Connection,
}

async fn tls(extra: Option<&Path>) -> Result<Arc<ClientConfig>, Failure> {
    let Some(file) = extra else {
        let base = TLS
            .get_or_try_init(|| async {
                let config = tokio::task::spawn_blocking(|| {
                    let builder = ClientConfig::builder_with_provider(Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ));
                    Ok::<_, rustls::Error>(
                        builder
                            .with_safe_default_protocol_versions()?
                            .with_platform_verifier()?
                            .with_no_client_auth(),
                    )
                })
                .await??;
                Ok::<_, Failure>(Arc::new(config))
            })
            .await?;
        return Ok(Arc::clone(base));
    };
    // A changed account trust file applies on the next recording. Never share extra roots
    // with another account.
    let file = file.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let roots = CertificateDer::pem_file_iter(file)?.collect::<Result<Vec<_>, _>>()?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Verifier::new_with_extra_roots(roots, Arc::clone(&provider))?;
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        Ok::<_, Failure>(Arc::new(config))
    })
    .await?
}

/// Upgrades one socket. A refusal during upgrade is classified by HTTP status alone.
pub(super) async fn open(connection: &Connection) -> Result<Speech, Failed> {
    let address = format!(
        "{ENDPOINT}?encoding=linear16&sample_rate=16000&channels=1&endpointing_ms=300&utterance_end_ms=1000&language={}&use_conversation_engine=true",
        connection.language
    );
    let mut request = address
        .into_client_request()
        .map_err(|_invalid_address| Failed::Refused)?;
    let headers = request.headers_mut();
    let bearer = Zeroizing::new(format!("Bearer {}", connection.token.as_str()));
    let mut authorization =
        HeaderValue::from_str(&bearer).map_err(|_invalid_token| Failed::SignIn)?;
    authorization.set_sensitive(true);
    headers.insert("authorization", authorization);
    headers.insert("x-app", HeaderValue::from_static("vscode"));
    headers.insert(
        "anthropic-client-platform",
        HeaderValue::from_static("claude_code_vscode"),
    );
    headers.insert(
        "x-config-keyterms",
        HeaderValue::from_str(&connection.hints).map_err(|_invalid_hints| Failed::Refused)?,
    );
    let tls = tls(connection.extra_ca.as_deref())
        .await
        .map_err(|_tls| Failed::Connection)?;
    let config = WebSocketConfig::default()
        .max_frame_size(Some(256 * 1024))
        .max_message_size(Some(256 * 1024));
    match connect_async_tls_with_config(request, Some(config), true, Some(Connector::Rustls(tls)))
        .await
    {
        Ok((socket, _)) => Ok(socket),
        Err(Error::Http(response)) if response.status().is_client_error() => {
            Err(match response.status().as_u16() {
                401 | 403 => Failed::SignIn,
                _ => Failed::Refused,
            })
        }
        Err(_) => Err(Failed::Connection),
    }
}
