//! Every name a session knows on its provider, which a seed crossing to another provider is cleaned
//! of: the provider's commands, skills and prompts, the agents the session offers, and the names
//! its tool-server tools are delivered under.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::mcp::server::McpToolDescription;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandEntry,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;

use crate::driver::session_control::SubagentDefinition;

/// The proposing conversation, its payer and the local definitions offered to its provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownNamesParams {
    /// The session.
    pub session_id: SessionId,
    /// The binding of the proposing run or its native parent, even if a later run moved.
    pub writer_binding: RuntimeBindingId,
    /// The proposing agent when it ran in its own process.
    pub independent_agent: Option<AgentId>,
    /// The driver and account the session runs on, which each entry carries.
    pub binding: ProviderCommandBinding,
    /// The helper definitions the session's spawn hands its provider.
    pub subagent_definitions: Vec<SubagentDefinition>,
}

/// One agent a session offers on its provider, by the name the lead hands work to it by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderAgent {
    /// The name.
    pub name: String,
    /// When the lead should hand work to it, where the provider gives a description.
    pub description: Option<String>,
}

/// A tool spelling observed on the writer's own conversation. It grants no access to the tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveredTool {
    /// The exact name in the provider's report.
    pub name: String,
    /// The server's description only when the provider identified the tool behind this name.
    pub description: Option<McpToolDescription>,
}

/// The names available for a crossing plan without launching a provider for discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderKnownNames {
    /// The commands, skills and prompts.
    pub entries: Vec<ProviderCommandEntry>,
    /// The agents.
    pub agents: Vec<ProviderAgent>,
    /// Delivered names from a listing or a verified call.
    pub tools: Vec<DeliveredTool>,
}

impl ProviderKnownNames {
    /// Starts with the native definitions offered to the writer. A live provider that lists
    /// the agents it actually loaded can replace these with its own answer.
    pub fn from_definitions(definitions: Vec<SubagentDefinition>) -> Self {
        Self {
            entries: Vec::new(),
            agents: definitions
                .into_iter()
                .map(|agent| ProviderAgent {
                    name: agent.name,
                    description: Some(agent.description),
                })
                .collect(),
            tools: Vec::new(),
        }
    }
}
