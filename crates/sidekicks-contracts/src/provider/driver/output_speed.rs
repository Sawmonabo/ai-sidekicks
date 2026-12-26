//! The provider's own report of its accelerated-output state on one binding.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::ProviderToken;
use crate::provider::driver::length_limits::{
    PROVIDER_DECLARED_TOKEN_MAX_LEN, PROVIDER_OUTPUT_SPEED_REASON_MAX_LEN,
};
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::text::FreeFormText;

/// A named output speed from a request, a catalog row or a provider declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderOutputSpeedLevel {
    /// The exact provider value.
    pub id: ProviderToken,
    /// The provider's display name, or the ID if no name was reported.
    pub name: ProviderToken,
    /// Which shortcut, if any, selects this level.
    pub kind: OutputSpeedKind,
}

/// Roles of the named levels in a model's output speed control.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum OutputSpeedKind {
    /// Explicitly clear the speed setting.
    Standard,
    /// The provider's fast toggle selects this exact level.
    Fast,
    /// A separate named tier with no fast toggle.
    Other,
}

/// The provider's own report of its accelerated-output state, held for the binding's life from the
/// first declaration the provider makes; absent until then and never stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderOutputSpeedState {
    /// The provider's level as sent; a level the driver does not list is kept, not coerced.
    pub declared: FreeFormText<PROVIDER_DECLARED_TOKEN_MAX_LEN>,
    /// A known speed represented by a provider state, even without selectable model tiers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderOutputSpeedLevel")]
    pub effective: Option<ProviderOutputSpeedLevel>,
    /// Original catalog names and roles used only while comparing a run with its declaration.
    #[serde(skip)]
    pub levels: Vec<ProviderOutputSpeedLevel>,
    /// The provider's own explanation, where it gave one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_OUTPUT_SPEED_REASON_MAX_LEN>")]
    pub reason: Option<FreeFormText<PROVIDER_OUTPUT_SPEED_REASON_MAX_LEN>>,
}

/// The TypeScript module of the output speed state.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/driver/output-speed",
    doc: "The provider's own report of its accelerated-output state on one binding.",
    definitions: &[
        Definition::read::<ProviderOutputSpeedState>(),
        Definition::read::<ProviderOutputSpeedLevel>(),
        Definition::read::<OutputSpeedKind>(),
    ],
    constants: &[],
    method_tables: &[],
};
