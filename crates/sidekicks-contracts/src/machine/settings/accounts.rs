//! Independent opt-ins for switching a provider's account and continuing a stopped chat.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use super::{ACCOUNT_SWITCH_THRESHOLD_MAX, ACCOUNT_SWITCH_THRESHOLD_MIN, MachineSettings};
use crate::provider::account::record::ProviderAccountId;
use crate::provider::id::ProviderId;
use crate::wire::integer::BoundedInt;
use crate::wire::list::unique_by;

/// How to choose among accounts with enough capacity for the current work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, VariantArray)]
#[serde(rename_all = "camelCase")]
pub enum AccountSwitchPreference {
    /// Prefer the account whose weekly window resets first.
    SoonestReset,
    /// Follow the person's saved order.
    AccountOrder,
}

/// One provider's choices. The service checks current account membership and capacity at use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountSwitchPolicy {
    /// The provider whose accounts may participate.
    pub provider: ProviderId,
    /// Allow automatic changes to the provider's current account.
    pub enabled: bool,
    /// Selected managed accounts in preference order. An empty list selects none.
    #[schemars(extend("uniqueItems" = true))]
    #[garde(custom(unique_by(ProviderAccountId::clone)))]
    pub accounts: Vec<ProviderAccountId>,
    /// Short-window usage percentage at which to look for a better account.
    pub short_threshold: BoundedInt<ACCOUNT_SWITCH_THRESHOLD_MIN, ACCOUNT_SWITCH_THRESHOLD_MAX>,
    /// Weekly usage percentage at which to look for a better account.
    pub weekly_threshold: BoundedInt<ACCOUNT_SWITCH_THRESHOLD_MIN, ACCOUNT_SWITCH_THRESHOLD_MAX>,
    /// How to rank eligible alternatives.
    pub preference: AccountSwitchPreference,
    /// Allow a single continuation when a chat stopped by a rolling limit has capacity again.
    pub auto_continue: bool,
}

impl MachineSettings {
    /// Both automatic actions are off when the provider has no saved policy.
    pub fn account_switch_policy(&self, provider: &ProviderId) -> Option<&AccountSwitchPolicy> {
        self.account_switching
            .iter()
            .find(|policy| &policy.provider == provider)
    }
}
