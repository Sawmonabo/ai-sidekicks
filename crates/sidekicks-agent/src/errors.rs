//! The saved agents' refusals: a definition this machine does not hold, a name another definition
//! in the same origin and scope holds, an update the definition cannot take, and a registry that
//! could not be read.

use sidekicks_contracts::agent::definition::refusal::AgentDefinitionUpdateRefusedReason;
use sidekicks_contracts::agent::definition::{AgentDefinitionId, ToolName};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;

/// Why a saved agent's read or write was refused; a refused write kept nothing.
#[derive(Debug, thiserror::Error)]
pub enum AgentDefinitionRefusal {
    /// No definition with this id is on this machine (`agent.definition.notFound`).
    #[error("No saved agent {definition_id} is on this machine.")]
    NotFound {
        /// The id asked for.
        definition_id: AgentDefinitionId,
    },
    /// Another definition in the same origin and scope holds the name under full-Unicode case
    /// folding (`agent.definition.nameConflict`).
    #[error("Another saved agent in that place is already named {}.", .name.as_str())]
    NameConflict {
        /// The name asked for.
        name: ToolName,
        /// The definition holding it; `None` when it was deleted between the refused write and
        /// the read that names it.
        existing_definition_id: Option<AgentDefinitionId>,
    },
    /// The update was refused: the definition is a plugin's agent, or a reattach named a record
    /// that is not orphaned (`agent.definition.updateRefused`).
    #[error("The saved agent {definition_id} cannot take that update.")]
    UpdateRefused {
        /// The definition.
        definition_id: AgentDefinitionId,
        /// Why.
        reason: AgentDefinitionUpdateRefusedReason,
    },
    /// The registry could not be read (`agent.definition.unreadable`).
    #[error("The saved agents could not be read.")]
    Unreadable,
}

impl AgentDefinitionRefusal {
    /// The refusal code this refusal answers on the wire.
    pub fn code(&self) -> RefusalCode {
        match self {
            Self::NotFound { .. } => RefusalCode::AgentDefinitionNotFound,
            Self::NameConflict { .. } => RefusalCode::AgentDefinitionNameConflict,
            Self::UpdateRefused { .. } => RefusalCode::AgentDefinitionUpdateRefused,
            Self::Unreadable => RefusalCode::AgentDefinitionUnreadable,
        }
    }
}
