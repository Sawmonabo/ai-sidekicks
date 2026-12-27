//! The push contract: a machine hands the control plane one sealed notice for one of the person's
//! devices, and the control plane delivers it through the person's own APNs or VAPID
//! credentials. The machine seals every notice to the device's own push key before it leaves, so
//! the control plane and the push services carry bytes they cannot open, and the control plane
//! stores nothing about a notice.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::base64::{Base64Bytes, Base64UrlText};
use crate::wire::instant::WireInstant;
use crate::wire::text::pattern_text;

ts_constants! {
    /// The most sealed bytes one push carries: every platform's 4 KB payload limit.
    pub const PUSH_SEALED_NOTICE_MAX_BYTES: usize = 4096;
    /// Every [`PushUrgency`].
    PUSH_URGENCIES = PushUrgency::VARIANTS;
}

/// How soon the push service delivers a notice: `Waiting on you` and a workflow's Notify step go
/// at `high`; `Finished` and `Failed` at `normal`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "lowercase")]
pub enum PushUrgency {
    /// Delivered at once.
    High,
    /// Delivered when the device is ready.
    Normal,
}

pattern_text! {
    /// The id a later notice for the same moment replaces an earlier one under: 1 to 32 base64url
    /// characters, which fits Web Push's `Topic` header, the tightest of the three platforms.
    pub struct PushCollapseId("^[A-Za-z0-9_-]{1,32}$");
}

/// The sender chooses the envelope before sealing it. Only APNs accepts silent withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum PushDelivery {
    /// A visible alert the iPhone extension opens.
    ApnsAlert,
    /// A background update telling the iPhone to remove a resolved alert.
    ApnsWithdrawal,
    /// A visible notice encrypted on the machine with RFC 8291.
    WebPush,
}

impl PushDelivery {
    /// The number of sealed bytes that fit once the provider envelope has been added.
    pub fn sealed_limit(self) -> usize {
        self.apns_payload("")
            .map_or(PUSH_SEALED_NOTICE_MAX_BYTES, |wrapper| {
                (PUSH_SEALED_NOTICE_MAX_BYTES - wrapper.len()) / 4 * 3
            })
    }

    fn apns_payload(self, sealed: &str) -> Option<Vec<u8>> {
        let aps = match self {
            Self::ApnsAlert => serde_json::json!({
                "alert":{"title":"A session changed.","body":"Open the app to see it."},
                "mutable-content":1
            }),
            Self::ApnsWithdrawal => serde_json::json!({"content-available":1}),
            Self::WebPush => return None,
        };
        Some(
            serde_json::json!({"aps":aps, "sealed": sealed})
                .to_string()
                .into_bytes(),
        )
    }
}

/// The public VAPID point the browser supplies to its push subscription.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DevicePushKeyReadResponse {
    /// Uncompressed P-256 point, base64url without padding.
    pub application_server_key: Base64UrlText<87, 87>,
}

/// One sealed push. Every push expires 24 hours after its moment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DevicePushSendRequest {
    /// The device the notice is for.
    pub device_id: DeviceId,
    /// The operation allowed on this device's registered platform.
    pub delivery: PushDelivery,
    /// The notice, sealed to the device's push key.
    pub sealed: Base64Bytes<PUSH_SEALED_NOTICE_MAX_BYTES>,
    /// Derived from the moment's stable id.
    pub collapse_id: PushCollapseId,
    /// How soon to deliver it.
    pub urgency: PushUrgency,
    /// When the push services drop it undelivered.
    #[garde(dive)]
    pub expires_at: WireInstant,
}

impl DevicePushSendRequest {
    /// The exact provider body, if the complete envelope fits in a single push.
    pub fn payload(&self) -> Option<Vec<u8>> {
        let bytes = self
            .delivery
            .apns_payload(self.sealed.as_str())
            .unwrap_or_else(|| self.sealed.decode());
        (bytes.len() <= PUSH_SEALED_NOTICE_MAX_BYTES).then_some(bytes)
    }
}

methods! {
    /// The push procedure the control plane serves.
    pub const PUSH_METHOD_DESCRIPTORS = [
        /// The signed-in device reads the public key before subscribing.
        DevicePushKeyRead = query "device.pushKey.read" {
            mutating: false,
            params: EmptyPayload,
            result: DevicePushKeyReadResponse,
            refusals: [DevicePushRefused],
        },
        /// Delivers one sealed notice to one of the person's devices.
        DevicePushSend = mutation "device.push.send" {
            mutating: true,
            params: DevicePushSendRequest,
            result: EmptyPayload,
            refusals: [DevicePushRefused],
        },
    ];
}

/// The TypeScript module of the push contract.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "push",
    doc: "The push contract: a machine hands the control plane one sealed notice for one of the \
          person's devices, sealed to the device's own push key.",
    definitions: &[
        Definition::read::<PushUrgency>(),
        Definition::read::<PushDelivery>(),
        Definition::read::<DevicePushKeyReadResponse>().checked(),
        Definition::read::<PushCollapseId>(),
        Definition::read::<DevicePushSendRequest>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PUSH_METHOD_DESCRIPTORS],
};
