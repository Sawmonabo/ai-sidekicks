//! Which provider runs an agent: the binding a saved definition and a running agent share, a
//! definition's default and per-provider bindings, and the bindings as the list serves them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::account::record::ProviderAccountId;
use crate::provider::declaration::ProviderOptionSettings;
use crate::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::wire::Never;
use crate::wire::integer::SafeInt;
use crate::wire::list::unique_by;
use crate::wire::text::FreeFormText;

/// A provider's own vocabulary word: a model id, an effort or a speed, free-form and bounded,
/// because the vocabulary is the provider's.
pub type ProviderToken = FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>;

/// The `effort` value of the effort control's automatic level on every provider: the model runs at
/// its own default level. The daemon reads it where a stored effort enters the driver contract.
pub const AUTO_EFFORT: &str = "auto";

/// A native agent file that leaves the model to its provider.
pub const INHERIT_MODEL: &str = "inherit";

/// The schema of a provider token or `null`, for a binding member a macro declares.
pub(crate) type NullableProviderToken = crate::wire::NullableSchema<ProviderToken>;

/// Declares a struct holding a provider binding's members, the provider, the model, the effort,
/// the output speed, the session options and the larger window, with the struct's own members
/// after the model.
macro_rules! provider_binding {
    ($(#[$attribute:meta])+ pub struct $name:ident { $($own:tt)* }) => {
        $(#[$attribute])+
        pub struct $name {
            /// The provider.
            pub provider_name: $crate::provider::id::ProviderId,
            /// The model.
            pub model_id: $crate::agent::definition::binding::ProviderToken,
            $($own)*
            /// The requested effort, or `null` to leave the choice to the provider.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::agent::definition::binding::NullableProviderToken")]
            pub effort: Option<$crate::agent::definition::binding::ProviderToken>,
            /// The output speed, where one was picked; a saved definition leaves it absent.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "crate::agent::definition::binding::ProviderToken")]
            pub output_speed: Option<$crate::agent::definition::binding::ProviderToken>,
            /// The values of the session options the driver declares, where any was set; an option
            /// left out keeps the provider's own value, and a saved definition leaves it absent.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "crate::provider::declaration::ProviderOptionSettings")]
            pub options: Option<$crate::provider::declaration::ProviderOptionSettings>,
            /// The larger window chosen, in tokens, recorded when picked and sent on every resume
            /// and turn; absent is the model's default window.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "crate::wire::integer::SafeInt<1>")]
            pub larger_window: Option<$crate::wire::integer::SafeInt<1>>,
        }
    };
}

pub(crate) use provider_binding;

provider_binding! {
    /// Which provider runs an agent, on which model, paying from which account, at which effort,
    /// speed and session options: one shape for a saved definition's bindings and a running
    /// agent's binding.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct AgentProviderBinding {
        /// The account, or `null` to follow the provider's current account, resolved at run
        /// start; not a foreign key, so a removed account refuses resolution rather than
        /// rewriting this.
        #[serde(deserialize_with = "crate::wire::nullable")]
        #[schemars(with = "crate::wire::NullableSchema<ProviderAccountId>")]
        pub provider_account_id: Option<ProviderAccountId>,
    }
}

/// A run can change individual settings on a saved binding. Omission keeps a saved choice
/// and an explicit null clears it so the provider can apply its current default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentBindingOverrides {
    /// Select this provider's binding in place of the definition's default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub provider_name: Option<ProviderToken>,
    /// Required for a provider the definition has no binding for.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderToken")]
    pub model_id: Option<ProviderToken>,
    /// The paying account, or null to follow the current account.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "crate::wire::NullableSchema<ProviderAccountId>")]
    pub provider_account_id: Option<Option<ProviderAccountId>>,
    /// The requested effort, or null for the provider's default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "NullableProviderToken")]
    pub effort: Option<Option<ProviderToken>>,
    /// The larger window in tokens, or null for the model's default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<1>>")]
    pub larger_window: Option<Option<SafeInt<1>>>,
    /// The speed, or null for the provider's default.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "NullableProviderToken")]
    pub output_speed: Option<Option<ProviderToken>>,
    /// The provider's session options, or null to leave them unset.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[schemars(with = "crate::wire::NullableSchema<ProviderOptionSettings>")]
    pub options: Option<Option<ProviderOptionSettings>>,
}

/// Refuses bindings that name one provider twice, so each provider resolves to exactly one binding.
/// A listed binding naming a provider no registered driver answers has no driver and is skipped.
/// The set of providers is open, so no schema rule states it: the daemon's check of a write is
/// where it holds.
fn binds_each_provider_once<'binding>(
    providers: impl IntoIterator<Item = Option<&'binding ProviderId>>,
) -> garde::Result {
    let providers: Vec<&ProviderId> = providers.into_iter().flatten().collect();
    unique_by::<[&ProviderId], _, _>(|provider: &&ProviderId| ProviderId::clone(provider))(
        providers.as_slice(),
        &(),
    )
}

/// A definition's bindings: the one used when a caller names no driver, and one per further
/// provider. The default is one the resolver may pick, never a fallback the others patch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|bindings: &Self, (): &()| binds_each_provider_once(
    std::iter::once(&bindings.default)
        .chain(&bindings.overrides)
        .map(|binding| Some(&binding.provider_name)),
)))]
pub struct AgentDefinitionBindings {
    /// The default binding.
    pub default: AgentProviderBinding,
    /// One binding per further provider.
    pub overrides: Vec<AgentProviderBinding>,
}

/// A write's bindings: `overrides` may be left out, and is stored as an empty list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|bindings: &Self, (): &()| binds_each_provider_once(
    std::iter::once(&bindings.default)
        .chain(bindings.overrides.iter().flatten())
        .map(AgentListedProviderBinding::provider_name),
)))]
pub struct AgentDefinitionBindingsDraft {
    /// The default binding.
    pub default: AgentListedProviderBinding,
    /// One binding per further provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<AgentListedProviderBinding>")]
    pub overrides: Option<Vec<AgentListedProviderBinding>>,
}

impl From<AgentDefinitionBindingsDraft> for AgentListedBindings {
    fn from(draft: AgentDefinitionBindingsDraft) -> Self {
        Self {
            default: draft.default,
            overrides: draft.overrides.unwrap_or_default(),
        }
    }
}

/// Declares one arm of [`AgentListedProviderBinding`]: the provider member it names, then the
/// members every listed binding carries.
macro_rules! listed_binding_arm {
    ($(#[doc = $doc:literal])+ $name:ident { $($provider:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        pub struct $name {
            $($provider)*
            /// The model.
            pub model_id: ProviderToken,
            /// The account, or `null` to follow the provider's current account.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<ProviderAccountId>")]
            pub provider_account_id: Option<ProviderAccountId>,
            /// The effort, or `null` for the driver's default.
            #[serde(deserialize_with = "crate::wire::nullable")]
            #[schemars(with = "crate::wire::NullableSchema<ProviderToken>")]
            pub effort: Option<ProviderToken>,
            /// The speed; a saved definition leaves it absent.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "ProviderToken")]
            pub output_speed: Option<ProviderToken>,
            /// The session option values; a saved definition leaves them absent.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "crate::provider::declaration::ProviderOptionSettings")]
            pub options: Option<crate::provider::declaration::ProviderOptionSettings>,
            /// The larger window chosen, in tokens.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "SafeInt<1>")]
            pub larger_window: Option<SafeInt<1>>,
        }
    };
}

listed_binding_arm! {
    /// A listed binding naming a provider a registered driver answers.
    SupportedListedBinding {
        /// The provider.
        pub provider_name: ProviderId,
        /// Only a provider no registered driver answers is named as the file gave it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub unsupported_provider_name: Option<Never>,
    }
}

listed_binding_arm! {
    /// A listed binding naming a provider no registered driver answers.
    UnsupportedListedBinding {
        /// A provider a registered driver answers is named by `providerName`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub provider_name: Option<Never>,
        /// The provider name the file gave.
        pub unsupported_provider_name: ProviderToken,
    }
}

/// A binding as the list serves it: `providerName` where the file names a provider a registered
/// driver answers, or `unsupportedProviderName`, the name the file gave, where none does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum AgentListedProviderBinding {
    /// A provider a registered driver answers.
    Supported(SupportedListedBinding),
    /// A provider no registered driver answers.
    Unsupported(UnsupportedListedBinding),
}

impl AgentListedProviderBinding {
    /// The provider, when a registered driver answers it.
    pub fn provider_name(&self) -> Option<&ProviderId> {
        match self {
            Self::Supported(binding) => Some(&binding.provider_name),
            Self::Unsupported(_) => None,
        }
    }
}

/// A definition's bindings as the list serves them, each provider bound once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|bindings: &Self, (): &()| binds_each_provider_once(
    std::iter::once(&bindings.default)
        .chain(&bindings.overrides)
        .map(AgentListedProviderBinding::provider_name),
)))]
pub struct AgentListedBindings {
    /// The default binding.
    pub default: AgentListedProviderBinding,
    /// One binding per further provider.
    pub overrides: Vec<AgentListedProviderBinding>,
}
