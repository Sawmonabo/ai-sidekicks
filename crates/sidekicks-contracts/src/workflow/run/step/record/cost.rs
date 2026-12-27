//! Charges for the exact requests in one workflow step or run.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::account::record::{BillingMode, ProviderAccountId};
use crate::session::cost::UsdMicros;
use crate::wire::integer::SafeInt;

/// Priced and unpriced requests are disjoint. Each figure is absent until at least one
/// request contributes to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowSpend {
    /// Sum of the committed prices, before rounding.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<UsdMicros>")]
    pub usd_micros: Option<UsdMicros>,
    /// Input and output tokens still awaiting a price.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<0>>")]
    pub unpriced_tokens: Option<SafeInt<0>>,
}

/// One account's share, retained even after the account is removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowPayerCost {
    /// The payer recorded on the original requests.
    pub provider_account_id: ProviderAccountId,
    /// This account's requests only.
    pub spend: WorkflowSpend,
}

/// Accounts with the same declared billing mode at the time of this read or receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowModeCost {
    /// Undeclared and removed accounts have unknown billing.
    pub billing_mode: BillingMode,
    /// Sum across these payers.
    pub total: WorkflowSpend,
    /// The original payers in order of first use.
    pub payers: Vec<WorkflowPayerCost>,
}

/// The cost of a step or run, absent when nothing was spent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowCost {
    /// Sum across all modes.
    pub total: WorkflowSpend,
    /// Each mode with the payers that contributed to it.
    pub modes: Vec<WorkflowModeCost>,
}
