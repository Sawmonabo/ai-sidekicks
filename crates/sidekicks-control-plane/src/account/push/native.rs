//! Compose uses the shared no-redirect, single-attempt client. The addresses
//! approved by this lookup are the exact addresses handed to the connector.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use p256::ecdsa::{Signature, SigningKey, signature::Signer as _};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use sidekicks_std::outbound_http::{KeptOutboundClient, read_capped_body};
use url::{Host, Url};

use super::delivery::{Delivery, Reply};

/// HTTP/2 connections can be reused across sends, with no automatic retries.
static CLIENT: KeptOutboundClient =
    KeptOutboundClient::new(2).single_attempt(Duration::from_secs(5));

/// A raw P-256 signature is exactly the two 32-byte integers used by JOSE.
pub(super) fn sign(key: &SigningKey, input: &[u8]) -> std::future::Ready<Option<[u8; 64]>> {
    let signature: Result<Signature, _> = key.try_sign(input);
    std::future::ready(signature.ok().map(|value| value.to_bytes().into()))
}

/// Literal addresses bypass the connector's resolver, so check them here.
/// Qualified names still have to resolve to a public destination when sending.
pub(super) fn allowed(url: &Url) -> bool {
    if url.port() == Some(0) {
        return false;
    }
    match url.host() {
        Some(Host::Domain(host)) => {
            let domain = host.trim_end_matches('.');
            domain.contains('.')
                && !domain.ends_with(".localhost")
                && !domain.ends_with(".internal")
                && !domain.ends_with(".local")
        }
        Some(Host::Ipv4(ip)) => public_destination(ip.into()),
        Some(Host::Ipv6(ip)) => public_destination(ip.into()),
        None => false,
    }
}

/// The connector resolves a host only through this restricted lookup.
struct PublicLookup;

impl Resolve for PublicLookup {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((host, 0)).await?;
            let mut public = addresses
                .filter(|address| public_destination(address.ip()))
                .peekable();
            if public.peek().is_none() {
                return Err(
                    Box::new(std::io::Error::from(std::io::ErrorKind::AddrNotAvailable)) as _,
                );
            }
            Ok(Box::new(public) as Addrs)
        })
    }
}

/// Only ordinary public unicast addresses. In particular, reject transition
/// prefixes carrying embedded destinations, local metadata and test networks.
fn public_destination(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !matches!(a, 0 | 224..=255)
                && !matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                )
                && ip.octets() != [168, 63, 129, 16]
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            matches!(a, 0x2000..=0x3fff)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

/// Bound both connection and response. Provider errors and endpoints stay private.
pub(super) async fn post(delivery: Delivery) -> Option<Reply> {
    let client = CLIENT
        .client_with::<reqwest::Error>(|builder| {
            Ok(builder
                .https_only(true)
                .no_proxy()
                .dns_resolver(Arc::new(PublicLookup))
                .timeout(Duration::from_secs(10)))
        })
        .ok()?;
    let mut request = client.post(delivery.url);
    for (name, value) in delivery.headers {
        request = request.header(name, value);
    }
    let response = request.body(delivery.body).send().await.ok()?;
    let status = response.status().as_u16();
    let body = if matches!(status, 400 | 410) {
        read_capped_body(response, 1024).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    Some(Reply::read(status, &body))
}
