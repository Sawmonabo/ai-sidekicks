//! Read a bounded delivery only after authenticating its bearer on the selected route.

use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{FromRequest as _, Request},
    http::{HeaderMap, StatusCode, header},
};
use serde_json::Value;
use sidekicks_contracts::canonical_json::check_json_depth;
use subtle::ConstantTimeEq as _;

const BODY_TIMEOUT: Duration = Duration::from_secs(15);

/// A presented or newly generated bearer. The token never enters the queue.
pub struct WebhookDigest(blake3::Hash);

impl WebhookDigest {
    /// Hashes a bearer for verification or storage.
    pub fn of(token: &str) -> Self {
        Self(blake3::hash(token.as_bytes()))
    }

    /// Accepts one Bearer header. Missing or repeated credentials match no issued token.
    pub(super) fn from_headers(headers: &HeaderMap) -> Self {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let token = values
            .next()
            .filter(|_| values.next().is_none())
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
            .map_or("", |(_, token)| token.trim());
        Self::of(token)
    }

    /// The verifier persisted by the issuer.
    pub fn stored(&self) -> String {
        self.0.to_hex().to_string()
    }

    /// Compares fixed-size digests even if there is no configured verifier.
    pub fn matches(&self, stored: &str) -> bool {
        let kept = blake3::Hash::from_hex(stored).ok();
        let expected = kept.unwrap_or_else(|| blake3::Hash::from_bytes([0; 32]));
        bool::from(expected.as_bytes().ct_eq(self.0.as_bytes())) && kept.is_some()
    }
}

/// A sender's retry key, scoped by its authenticated destination.
#[derive(Clone)]
pub struct WebhookDeliveryId(String);

impl WebhookDeliveryId {
    /// The original spelling, with no normalization that could collapse two deliveries.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn read(headers: &HeaderMap) -> Result<Option<Self>, StatusCode> {
        let mut values = headers.get_all("idempotency-key").iter();
        let Some(first) = values.next() else {
            return Ok(None);
        };
        let key = first.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        if values.next().is_some()
            || !(1..=128).contains(&key.len())
            || !key.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(Some(Self(key.to_owned())))
    }
}

pub(super) struct Payload {
    pub(super) delivery: Option<WebhookDeliveryId>,
    pub(super) hash: blake3::Hash,
    pub(super) input: Value,
}

/// Keep Axum's 2 MiB limit, and leave room for the queue and run input containers.
pub(super) async fn read(request: Request) -> Result<Payload, StatusCode> {
    let delivery = WebhookDeliveryId::read(request.headers())?;
    let bytes = tokio::time::timeout(BODY_TIMEOUT, Bytes::from_request(request, &()))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|error| error.status())?;
    let input = if bytes.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?
    };
    check_json_depth(&input).map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(Payload {
        delivery,
        hash: blake3::hash(&bytes),
        input,
    })
}
