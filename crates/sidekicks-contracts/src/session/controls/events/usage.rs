//! The session's usage notice and the actions the provider offered for this occurrence.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::ProviderToken;
use crate::machine::settings::LastLeadModel;
use crate::provider::account::methods::{ProviderUsageAccount, ProviderWorkspaceEmailKind};
use crate::release_manifest::Sha256Hex;
use crate::web_address::WebAddress;
use crate::wire::instant::WireInstant;
use crate::wire::list::BoundedVec;
use crate::wire::text::{FreeFormText, NulFreeText};

/// The provider's text and offered actions, without its private response or raw action names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageLimitCard {
    /// The provider's title. A time placeholder is filled in the machine's clock.
    pub title: FreeFormText<1024>,
    /// The provider can leave the explanation empty.
    pub description: NulFreeText<4096>,
    /// The instant for the provider's time placeholder, when known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    pub resets_at: Option<WireInstant>,
    /// Only provider-supported actions, in the order offered.
    pub actions: BoundedVec<UsageLimitAction, 0, 8>,
    /// A new turn retires a dismissible notice.
    pub dismiss_on_turn: bool,
    /// Whether the person can continue on the provider's automatic model.
    pub can_continue: bool,
}

/// A visible provider label and the action behind it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageLimitAction {
    /// Verbatim button label.
    pub label: FreeFormText<256>,
    /// What a press requests.
    pub target: UsageLimitTarget,
}

/// A press opens a browser destination or uses the same account actions as the usage controls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
pub enum UsageLimitTarget {
    /// Open the provider's web address.
    Open {
        /// A checked browser destination.
        address: WebAddress,
    },
    /// Ask the workspace owner for credits or a higher limit.
    Notify {
        /// Which provider email the person selected.
        kind: ProviderWorkspaceEmailKind,
    },
    /// Show the account's earned resets and require confirmation before redemption.
    Reset {},
}

/// The latest session remedy. Dismissing the card does not release the model to restore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageNotice {
    /// The original login for workspace and reset actions.
    pub account: ProviderUsageAccount,
    /// A backend occurrence can update its words without offering the same decision twice.
    pub occurrence: Sha256Hex,
    /// Absent once the banner has settled.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UsageLimitCard")]
    pub card: Option<UsageLimitCard>,
    /// Kept until a confirmed return or a superseding manual selection.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "UsageRoute")]
    pub route: Option<UsageRoute>,
}

/// The exact model, effort and window on both sides of an automatic switch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageRoute {
    /// The person's prior choice.
    pub ordinary: LastLeadModel,
    /// The confirmed catalog destination.
    pub temporary: LastLeadModel,
    /// The destination name for the next confirmed receipt.
    pub display_name: ProviderToken,
    /// Whether an interrupted settings update needs reconciliation.
    pub phase: UsagePhase,
}

/// A pending move never proves that the provider accepted the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum UsagePhase {
    /// The person accepted a lower-credit offer. An interrupted request needs confirmation.
    Accepting,
    /// The ordinary choice was saved before sending the move.
    Leaving,
    /// The temporary choice is in use.
    Temporary,
    /// A full reading allowed a move back.
    Returning,
}

/// A single historical receipt, written with the binding it describes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageModelSwitch {
    /// The provider's name for the newly selected model.
    pub display_name: ProviderToken,
    /// True when ordinary usage returned.
    pub restored: bool,
}

/// The answer to the specific lower-credit suggestion shown after a lead turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum LowerCreditChoice {
    /// Use the offered model at its default effort.
    Switch,
    /// Keep this session's model.
    Keep,
    /// Keep this model and dismiss future suggestions across sign-ins.
    Never,
}
