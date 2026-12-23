//! The one TLS connector shared by clients that supply their own socket.

use std::io;
use std::sync::Arc;

use rustls_platform_verifier::BuilderVerifierExt as _;
use tokio::sync::OnceCell;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{self, ClientConfig};

static TLS: OnceCell<TlsConnector> = OnceCell::const_new();

/// Uses the platform trust store. Reports configuration and initialization errors.
pub async fn connector() -> io::Result<&'static TlsConnector> {
    TLS.get_or_try_init(|| async {
        tokio::task::spawn_blocking(|| {
            let config = ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()?
            .with_platform_verifier()?
            .with_no_client_auth();
            Ok::<_, rustls::Error>(TlsConnector::from(Arc::new(config)))
        })
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)
    })
    .await
}
