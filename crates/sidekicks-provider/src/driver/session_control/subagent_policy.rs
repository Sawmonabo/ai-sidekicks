//! The native helper limits and definitions a session opens with.

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::wire::integer::SafeInt;

use crate::driver::agent_run::memory::AgentMemory;
use crate::driver::native_helpers::{HelperServer, NativeAgentOptions};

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
    /// Only the matching provider sees its source-specific fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeAgentOptions>,
    /// Exact inline declarations for this process alone.
    #[serde(skip)]
    pub servers: Option<Vec<HelperServer>>,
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
    /// The model rounds the daemon counts before asking the agent for its report.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub turn_cap: Option<SafeInt<1>>,
    /// Only this agent's own hooks, kept apart from the daemon's hooks.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub hooks: Option<AgentHooks>,
    /// The captured folder and scope, with its index active only when memory is on.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    pub memory: Option<AgentMemory>,
}

impl SubagentDefinition {
    /// The original instructions, with the active notes index for a helper that needs it.
    pub fn prompt(&self) -> String {
        match &self.memory {
            Some(memory) => memory.with_instructions(&self.prompt).into_owned(),
            None => self.prompt.clone(),
        }
    }
}

impl SubagentPolicy {
    /// Zero hides new cross-provider starts. Calls controlling existing work
    /// keep their own permissions and do not require an opening.
    pub fn allows_callback(policy: Option<&Self>, name: &str) -> bool {
        name != crate::driver::native_helpers::AGENT_RUN
            || !matches!(policy, Some(Self::Disabled {}))
    }

    /// Reads a newly enabled helper's index, keeping the instructions captured at launch.
    pub async fn enable_memory(
        &mut self,
        guest: Option<&crate::wsl::GuestHome>,
    ) -> std::io::Result<()> {
        if let Self::Enabled { definitions, .. } = self {
            for memory in definitions
                .iter_mut()
                .filter_map(|helper| helper.memory.as_mut())
            {
                memory
                    .enable(guest.map(|home| (&home.place, home.mounted_data.as_path())))
                    .await?;
            }
        }
        Ok(())
    }

    /// Removes the index and write permission without losing a helper’s original instructions.
    pub fn disable_memory(&mut self) {
        if let Self::Enabled { definitions, .. } = self {
            for memory in definitions
                .iter_mut()
                .filter_map(|helper| helper.memory.as_mut())
            {
                memory.disable();
            }
        }
    }

    /// The active native helpers, empty while delegation is disabled.
    pub fn definitions(&self) -> &[SubagentDefinition] {
        match self {
            Self::Enabled { definitions, .. } => definitions,
            Self::Disabled {} => &[],
        }
    }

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
