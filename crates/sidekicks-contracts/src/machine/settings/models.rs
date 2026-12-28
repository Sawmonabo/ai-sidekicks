//! The model choices shared across projects.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use crate::provider::id::ProviderId;
use crate::wire::integer::SafeInt;
use crate::wire::{NullableSchema, nullable};

/// The lead's model and effort the person last picked, which a new session starts on while
/// `newSessionCarriesLastModel` is on. The service writes it each time a pick moves it; `effort`
/// `null` is the driver's default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LastLeadModel {
    /// The provider.
    pub provider_name: ProviderId,
    /// The model.
    pub model_id: ProviderToken,
    /// The effort, or `null` for the driver's default.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<ProviderToken>")]
    pub effort: Option<ProviderToken>,
    /// The picked larger window in tokens, absent for the model's default window.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub larger_window: Option<SafeInt<1>>,
}

impl From<&AgentProviderBinding> for LastLeadModel {
    fn from(binding: &AgentProviderBinding) -> Self {
        Self {
            provider_name: binding.provider_name.clone(),
            model_id: binding.model_id.clone(),
            effort: binding.effort.clone(),
            larger_window: binding.larger_window,
        }
    }
}

/// The provider and model Generate writes its commit and pull-request text with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommitTextModel {
    /// The provider.
    pub provider: ProviderId,
    /// The model.
    pub model_id: ProviderToken,
    /// Whether this is the larger of two catalog windows sharing the model id.
    pub larger_window: bool,
}
