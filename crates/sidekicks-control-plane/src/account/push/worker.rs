//! The Worker signs through Web Crypto and sends one bounded Fetch. Neither
//! thrown JS values nor response bodies are propagated into account errors.

use p256::ecdsa::SigningKey;
use p256::pkcs8::EncodePrivateKey as _;
use url::Url;
use worker::js_sys::{Promise, Uint8Array};
use worker::send::SendFuture;
use worker::wasm_bindgen::prelude::*;
use worker::wasm_bindgen_futures::JsFuture;

use super::delivery::{Delivery, Reply};

#[wasm_bindgen(module = "/js/push.mjs")]
extern "C" {
    #[wasm_bindgen(js_name = signPushToken)]
    fn sign_token(der: &[u8], input: &[u8]) -> Promise;

    #[wasm_bindgen(js_name = postPush)]
    fn post_push(url: &str, headers: &str, bytes: &[u8]) -> Promise;
}

/// Web Crypto returns the fixed-width JOSE signature directly.
pub(super) fn sign<'a>(
    key: &'a SigningKey,
    input: &'a [u8],
) -> impl Future<Output = Option<[u8; 64]>> + Send + 'a {
    SendFuture::new(async move {
        let der = key.to_pkcs8_der().ok()?;
        let answer = JsFuture::from(sign_token(der.as_bytes(), input))
            .await
            .ok()?;
        Uint8Array::new(&answer).to_vec().try_into().ok()
    })
}

/// Fetch does not expose resolved addresses. Limit arbitrary subscriptions to
/// browser push service origins and keep their opaque paths and queries intact.
pub(super) fn allowed(url: &Url) -> bool {
    let Some(domain) = url.domain() else {
        return false;
    };
    url.port().is_none()
        && (domain == "fcm.googleapis.com"
            || [
                "notify.windows.com",
                "push.services.mozilla.com",
                "push.apple.com",
            ]
            .into_iter()
            .any(|service| {
                domain == service
                    || domain
                        .strip_suffix(service)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }))
}

/// Share the status and only the limited error body with native reply handling.
pub(super) fn post(delivery: Delivery) -> impl Future<Output = Option<Reply>> + Send {
    SendFuture::new(async move {
        let headers = serde_json::to_string(&delivery.headers).ok()?;
        let result = JsFuture::from(post_push(delivery.url.as_str(), &headers, &delivery.body))
            .await
            .ok()?
            .as_string()?;
        let (status, body): (u16, String) = serde_json::from_str(&result).ok()?;
        Some(Reply::read(status, body.as_bytes()))
    })
}
