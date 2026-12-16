//! The native helper limits and definitions a session opens with.

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::wire::integer::SafeInt;

/// Which helpers a provider can run inside the session. The provider enforces its own limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "policy",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SubagentPolicy {
    /// No helpers.
    Disabled {},
    /// Helpers run.
    Enabled {
        /// How many run at once, or `None` for the provider's own limit.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "sidekicks_contracts::wire::present"
        )]
        helpers_at_once: Option<SafeInt<1>>,
        /// Layers below the lead where supported. One permits helpers without nesting.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "sidekicks_contracts::wire::present"
        )]
        helper_depth: Option<SafeInt<1>>,
        /// The helpers the lead can hand work to.
        definitions: Vec<SubagentDefinition>,
    },
}

/// One helper as each driver maps it onto its provider's own form; the members past `name`,
/// `prompt` and `description` are mapped where the provider supports them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentDefinition {
    /// The helper's name.
    pub name: String,
    /// The helper's own instructions.
    pub prompt: String,
    /// When the lead should hand work to it.
    pub description: String,
    /// Its model.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub model: Option<ProviderToken>,
    /// The tools it may use.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub tools: Option<Vec<String>>,
    /// Its reasoning effort.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub effort: Option<ProviderToken>,
    /// How many turns it may take.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub max_turns: Option<SafeInt<1>>,
}

impl SubagentPolicy {
    /// Zero withholds the helper tool. An unset limit leaves the provider's own value in effect.
    pub fn from_helper_limit(
        helpers_at_once: Option<SafeInt<0>>,
        helper_depth: Option<SafeInt<1>>,
        definitions: Vec<SubagentDefinition>,
    ) -> Self {
        let helpers_at_once = match helpers_at_once {
            Some(count) => {
                let Some(limit) = SafeInt::<1>::new(count.get()) else {
                    return Self::Disabled {};
                };
                Some(limit)
            }
            None => None,
        };
        Self::Enabled {
            helpers_at_once,
            helper_depth,
            definitions,
        }
    }
}
