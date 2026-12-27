//! The sealed body, provider headers and the limited set of permanent rejections.
//! Nothing here logs a destination, token, notice or provider response.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::device::PushPlatform;
use sidekicks_contracts::push::{DevicePushSendRequest, PushDelivery, PushUrgency};
use url::Url;

use super::{Registration, transport};
use crate::account::settings::AccountSettings;

/// Apple tokens are opaque bytes represented as hex. Only Web Push supplies a URL.
pub(super) fn endpoint(platform: PushPlatform, address: &str) -> Option<Url> {
    match platform {
        PushPlatform::Apns => {
            if address.is_empty()
                || !address.len().is_multiple_of(2)
                || !address.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return None;
            }
            Url::parse(&format!("https://api.push.apple.com/3/device/{address}")).ok()
        }
        PushPlatform::WebPush => {
            let url = Url::parse(address).ok()?;
            (url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && transport::allowed(&url))
            .then_some(url)
        }
    }
}

/// One request with no retry or redirect. Web Push TTL is set just before sending.
pub(super) struct Delivery {
    /// Exact authorized service endpoint.
    pub(super) url: Url,
    /// Provider metadata, including the authorization token.
    pub(super) headers: BTreeMap<&'static str, String>,
    /// The sealed body in the selected envelope.
    pub(super) body: Vec<u8>,
    /// Whether a relative TTL is required.
    web: bool,
}

impl Delivery {
    /// Bind the platform, origin and operation before signing.
    pub(super) async fn prepare(
        settings: &AccountSettings,
        registration: &Registration,
        request: &DevicePushSendRequest,
        now: Timestamp,
        expires: Timestamp,
    ) -> Option<Self> {
        let body = request.payload()?;
        let url = endpoint(registration.push_platform, &registration.push_address)?;
        let high = request.urgency == PushUrgency::High;
        let collapse = request.collapse_id.as_str().to_owned();
        let headers = match (registration.push_platform, request.delivery) {
            (PushPlatform::Apns, PushDelivery::ApnsAlert | PushDelivery::ApnsWithdrawal) => {
                let silent = request.delivery == PushDelivery::ApnsWithdrawal;
                let (topic, auth) = settings.push.apns(now.as_second()).await?;
                BTreeMap::from([
                    ("authorization", auth),
                    ("content-type", "application/json".to_owned()),
                    ("apns-topic", topic.to_owned()),
                    (
                        "apns-push-type",
                        if silent { "background" } else { "alert" }.to_owned(),
                    ),
                    (
                        "apns-priority",
                        if silent || !high { "5" } else { "10" }.to_owned(),
                    ),
                    ("apns-collapse-id", collapse),
                    ("apns-expiration", expires.as_second().to_string()),
                ])
            }
            (PushPlatform::WebPush, PushDelivery::WebPush) => {
                let auth = settings
                    .push
                    .vapid(
                        &url.origin().ascii_serialization(),
                        settings.origin_text.as_str(),
                        now.as_second(),
                    )
                    .await?;
                BTreeMap::from([
                    ("authorization", auth),
                    ("content-type", "application/octet-stream".to_owned()),
                    ("content-encoding", "aes128gcm".to_owned()),
                    ("topic", collapse),
                    ("urgency", if high { "high" } else { "normal" }.to_owned()),
                ])
            }
            (PushPlatform::Apns, PushDelivery::WebPush)
            | (PushPlatform::WebPush, PushDelivery::ApnsAlert | PushDelivery::ApnsWithdrawal) => {
                return None;
            }
        };
        Some(Self {
            url,
            headers,
            body,
            web: request.delivery == PushDelivery::WebPush,
        })
    }

    /// Use only the remaining lifetime and attempt the delivery once.
    pub(super) async fn post(mut self, remaining_seconds: i64) -> Option<Reply> {
        if self.web {
            self.headers.insert("ttl", remaining_seconds.to_string());
        }
        transport::post(self).await
    }
}

/// Only Apple token rejections need a response body.
pub(super) struct Reply {
    /// HTTP status of this submission.
    status: u16,
    /// The APNs failure, when recognized.
    failure: Option<AppleFailure>,
}

/// The APNs fields used to decide whether to drop this address.
#[derive(Deserialize)]
struct AppleFailure {
    /// Apple's machine-readable code.
    reason: String,
    /// When Apple confirmed that the token expired, in Unix milliseconds.
    timestamp: Option<i64>,
}

impl Reply {
    /// A malformed error body never triggers expiration on its own.
    pub(super) fn read(status: u16, body: &[u8]) -> Self {
        Self {
            status,
            failure: serde_json::from_slice(body).ok(),
        }
    }

    /// The push service accepted the notice for delivery.
    pub(super) fn accepted(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Compare Apple's invalidation instant with the latest registration. Keep
    /// registrations on ambiguous service, topic, signing or payload errors.
    pub(super) fn expired(&self, registration: &Registration) -> bool {
        match registration.push_platform {
            PushPlatform::WebPush => matches!(self.status, 404 | 410),
            PushPlatform::Apns => self.failure.as_ref().is_some_and(|failure| {
                match (self.status, failure.reason.as_str()) {
                    (400, "BadDeviceToken") => true,
                    (410, "ExpiredToken" | "Unregistered") => failure
                        .timestamp
                        .is_some_and(|ms| ms >= registration.push_registered_at_ms),
                    _ => false,
                }
            }),
        }
    }
}
