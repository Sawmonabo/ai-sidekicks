//! The full attention read and this device's banner delivery role.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::AttentionItem;

/// The whole projection, as every emission of `attention.subscribe` carries it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AttentionProjection {
    /// Every entry.
    #[garde(dive)]
    pub items: Vec<AttentionItem>,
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
