//! The full attention read and this device's banner delivery role.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{AttentionId, AttentionItem};
use crate::machine::settings::NotificationKind;
use crate::push::PushCollapseId;
use crate::wire::integer::SafeInt;

/// The whole projection, as every emission of `attention.subscribe` carries it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionProjection {
    /// Every entry.
    #[garde(dive)]
    pub items: Vec<AttentionItem>,
    /// Decisions for a connected device's whole-machine subscription. Each window
    /// lists its candidates in priority order. Only the first enabled kind posts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[garde(dive)]
    pub device_banners: Vec<Vec<DeviceBanner>>,
    /// Machine attention version of a linked device's whole projection, even if empty.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    #[garde(skip)]
    pub device_version: Option<SafeInt<0>>,
    /// Whether a desktop on this machine is handling banners, for the login task.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    #[garde(skip)]
    pub has_banner_poster: Option<bool>,
    /// How the elected desktop posts. Absent on every other subscription.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BannerDelivery")]
    #[garde(skip)]
    pub banner_delivery: Option<BannerDelivery>,
}

/// A banner that passed the shared quiet and mute rules, before device switches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DeviceBanner {
    /// Machine attention version at the first decision, shared with push delivery.
    pub decision: SafeInt<1>,
    /// The entry carrying the words and destination.
    pub entry_id: AttentionId,
    /// The same platform tag as a push from this machine.
    pub collapse_id: PushCollapseId,
    /// The switch to apply on the device.
    pub kind: NotificationKind,
}

/// Where the desktop sends an eligible banner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum BannerDelivery {
    /// Posted by the desktop's notification API.
    Desktop,
    /// Posted through the service's persistent connection to the notification server at settle.
    Service,
    /// No notification server is available in this session.
    Unavailable,
}
