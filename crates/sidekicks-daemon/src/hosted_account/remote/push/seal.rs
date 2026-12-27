//! Seal only the public notification fields. The provider and control plane receive
//! ciphertext, the opaque replacement id, priority and expiry.

use hpke::aead::AesGcm256;
use hpke::kdf::HkdfSha256;
use hpke::kem::XWing;
use hpke::{Deserializable as _, Kem, OpModeS, Serializable as _};
use jiff::{SignedDuration, Timestamp};
use sidekicks_contracts::attention::{PUSH_ENCAPSULATED_KEY_BYTES, PUSH_INFO, PushNotice};
use sidekicks_contracts::device::DeviceNotificationSettingsUpdateRequest;
use sidekicks_contracts::machine::settings::NotificationKind;
use sidekicks_contracts::push::{DevicePushSendRequest, PushDelivery, PushUrgency};
use sidekicks_contracts::wire::base64::Base64Bytes;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_session::attention::service::push::DevicePush;

// An X-Wing encapsulation and the AES-GCM tag. A browser also needs the RFC 8291
// salt, record size, key-id length, public point, delimiter and second tag.
const HPKE_OVERHEAD: usize = PUSH_ENCAPSULATED_KEY_BYTES + 16;
const WEB_OVERHEAD: usize = 16 + 4 + 1 + 65 + 1 + 16;

/// Prepare one signed call's body. Never downgrade a failed web seal to APNs.
pub(super) fn request(mut push: DevicePush) -> Option<DevicePushSendRequest> {
    let web = push.settings.web_push_keys.as_ref();
    let now = Timestamp::now();
    let (delivery, collapse_id, urgency, at) = match &push.notice {
        PushNotice::Show {
            collapse_id,
            kind,
            at,
            ..
        } => (
            if web.is_some() {
                PushDelivery::WebPush
            } else {
                PushDelivery::ApnsAlert
            },
            collapse_id.clone(),
            match kind {
                NotificationKind::WaitingOnYou | NotificationKind::NotifyStep => PushUrgency::High,
                NotificationKind::Finished | NotificationKind::Failed => PushUrgency::Normal,
            },
            at.timestamp()?.min(now),
        ),
        PushNotice::Withdraw { collapse_id, .. } => {
            if web.is_some() {
                return None;
            }
            (
                PushDelivery::ApnsWithdrawal,
                collapse_id.clone(),
                PushUrgency::Normal,
                now,
            )
        }
    };
    let expiry = at.checked_add(SignedDuration::from_hours(24)).ok()?;
    if expiry <= now {
        return None;
    }
    let overhead = HPKE_OVERHEAD + if web.is_some() { WEB_OVERHEAD } else { 0 };
    let body = plaintext(
        &mut push.notice,
        delivery.sealed_limit().checked_sub(overhead)?,
    )?;
    let mut sealed = seal(&push.settings, &body)?;
    if let Some(keys) = web {
        let point =
            web_push_native::p256::PublicKey::from_sec1_bytes(&keys.p256dh.decode()).ok()?;
        let auth = <[u8; 16]>::try_from(keys.auth.decode()).ok()?;
        sealed = web_push_native::encrypt(sealed, &point, &auth.into()).ok()?;
    }
    if sealed.len() > delivery.sealed_limit() {
        return None;
    }
    Some(DevicePushSendRequest {
        device_id: push.device_id,
        delivery,
        sealed: Base64Bytes::encode(&sealed)?,
        collapse_id,
        urgency,
        expires_at: WireInstant::from_timestamp(expiry)?,
    })
}

fn seal(settings: &DeviceNotificationSettingsUpdateRequest, body: &[u8]) -> Option<Vec<u8>> {
    let key = <XWing as Kem>::PublicKey::from_bytes(settings.push_key.as_bytes()).ok()?;
    let (enc, ciphertext) = hpke::single_shot_seal::<AesGcm256, HkdfSha256, XWing>(
        &OpModeS::Base,
        &key,
        PUSH_INFO.as_bytes(),
        body,
        &[],
    )
    .ok()?;
    let mut payload = enc.to_bytes().to_vec();
    payload.extend_from_slice(&ciphertext);
    Some(payload)
}

// Preserve the full notice unless the serialized UTF-8 bytes exceed the actual
// provider envelope. Shorten only display text, never the address, time or id.
fn plaintext(notice: &mut PushNotice, limit: usize) -> Option<Vec<u8>> {
    let full = serde_json::to_vec(&*notice).ok()?;
    if full.len() <= limit {
        return Some(full);
    }
    let PushNotice::Show {
        display_name,
        state_word,
        kind,
        machine_name,
        ..
    } = notice
    else {
        return None;
    };
    let mut excess = full.len() - limit;
    if *kind == NotificationKind::NotifyStep {
        fit(state_word, &mut excess)?;
    }
    fit(display_name, &mut excess)?;
    if let Some(name) = machine_name {
        fit(name, &mut excess)?;
    }
    if excess > 0 {
        return None;
    }
    serde_json::to_vec(&*notice).ok()
}

fn fit(text: &mut NonEmptyText, excess: &mut usize) -> Option<()> {
    if *excess == 0 {
        return Some(());
    }
    let original = text.as_str();
    let encoded = serde_json::to_vec(original).ok()?.len();
    let minimal = serde_json::to_vec("…").ok()?.len();
    if encoded <= minimal {
        return Some(());
    }
    let target = encoded.saturating_sub(*excess).max(minimal);
    let mut low = 0;
    let mut high = original.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let bytes = original.floor_char_boundary(mid);
        if serde_json::to_vec(&original[..bytes]).ok()?.len() + "…".len() <= target {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let value = format!("{}…", &original[..original.floor_char_boundary(low)]);
    *excess = excess.saturating_sub(encoded - serde_json::to_vec(&value).ok()?.len());
    *text = NonEmptyText::new(value)?;
    Some(())
}
