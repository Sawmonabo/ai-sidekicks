//! Provider signing credentials stay in the router. Only the public application
//! server key is returned to a browser. The two registrations are independent.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::lock::Mutex;
use p256::ecdsa::SigningKey;
use p256::pkcs8::DecodePrivateKey as _;
use serde_json::{Value, json};
use sidekicks_contracts::wire::base64::Base64UrlText;

use super::transport;
use crate::account::aasa::APPLE_APP_IDENTIFIER;
use crate::account::settings::{APNS_KEY_ID, APNS_PRIVATE_KEY, APNS_TEAM_ID, VAPID_PRIVATE_KEY};

/// Optional credentials supplied by this operator. An absent or unreadable
/// credential leaves only its own push service unavailable.
pub(in crate::account) struct Credentials {
    /// Web Push application server key.
    vapid: Option<SigningKey>,
    /// The optional APNs identity.
    apple: Option<Apple>,
}

/// An APNs provider key and its most recent bearer token.
struct Apple {
    /// The signing half of the Apple-issued key.
    key: SigningKey,
    /// Identifies this key to Apple.
    key_id: String,
    /// Identity of the issuing team.
    team: String,
    /// Application receiving the notification.
    bundle: String,
    /// Issue time in seconds and authorization header.
    token: Mutex<Option<(i64, String)>>,
}

impl Credentials {
    /// Worker bindings and the native protected file loader supply the same PKCS#8 PEM.
    pub(in crate::account) fn read(read: &impl Fn(&'static str) -> Option<String>) -> Self {
        Self {
            vapid: read(VAPID_PRIVATE_KEY).as_deref().and_then(signing_key),
            apple: Apple::read(read),
        }
    }

    /// The uncompressed public point used both at subscription and at delivery.
    pub(super) fn public_key(&self) -> Option<Base64UrlText<87, 87>> {
        let point = self.vapid.as_ref()?.verifying_key().to_sec1_point(false);
        Base64UrlText::encode(point.as_bytes())
    }

    /// Bind each VAPID token to the exact destination origin for one hour.
    pub(super) async fn vapid(&self, audience: &str, subject: &str, now: i64) -> Option<String> {
        let token = sign(
            self.vapid.as_ref()?,
            json!({"typ":"JWT","alg":"ES256"}),
            json!({"aud":audience,"sub":subject,"exp":now + 3600}),
        )
        .await?;
        Some(format!(
            "vapid t={token}, k={}",
            self.public_key()?.as_str()
        ))
    }

    /// Apple requires a token less than an hour old and rejects frequent rotations
    /// on the same connection. Share it across concurrent sends on this router.
    pub(super) async fn apns(&self, now: i64) -> Option<(&str, String)> {
        let apple = self.apple.as_ref()?;
        let mut token = apple.token.lock().await;
        if let Some((issued, cached)) = &*token
            && (0..45 * 60).contains(&(now - issued))
        {
            return Some((&apple.bundle, cached.clone()));
        }
        let signed = sign(
            &apple.key,
            json!({"alg":"ES256","kid":apple.key_id}),
            json!({"iss":apple.team,"iat":now}),
        )
        .await?;
        let bearer = format!("bearer {signed}");
        *token = Some((now, bearer.clone()));
        Some((&apple.bundle, bearer))
    }
}

impl Apple {
    /// Use the app identifier prefix unless the team is specified separately.
    fn read(read: &impl Fn(&'static str) -> Option<String>) -> Option<Self> {
        let app = read(APPLE_APP_IDENTIFIER)?;
        let (prefix, bundle) = app.split_once('.')?;
        let team = read(APNS_TEAM_ID)
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| prefix.to_owned());
        let key_id = read(APNS_KEY_ID)?;
        if ![&team, &key_id]
            .into_iter()
            .all(|name| name.len() == 10 && name.bytes().all(|b| b.is_ascii_alphanumeric()))
            || bundle.is_empty()
            || !bundle
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        {
            return None;
        }
        Some(Self {
            key: signing_key(&read(APNS_PRIVATE_KEY)?)?,
            key_id,
            team,
            bundle: bundle.to_owned(),
            token: Mutex::new(None),
        })
    }
}

/// The first-run key file can include comments before its PEM block.
fn signing_key(pem: &str) -> Option<SigningKey> {
    let start = pem.find("-----BEGIN PRIVATE KEY-----")?;
    SigningKey::from_pkcs8_pem(&pem[start..]).ok()
}

/// Sign the exact two base64url segments that appear on the wire.
async fn sign(key: &SigningKey, header: Value, claims: Value) -> Option<String> {
    let encode = |part: Value| URL_SAFE_NO_PAD.encode(part.to_string());
    let input = format!("{}.{}", encode(header), encode(claims));
    let signature = transport::sign(key, input.as_bytes()).await?;
    Some(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
}
