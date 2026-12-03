//! How each of the daemon's own agent tools is gated, declared once beside the tool's contract,
//! and the map the approval seam reads those declarations from.

use std::collections::HashMap;

use serde_json::{Map, Value};
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;

use crate::tools::session;

/// How one of the daemon's own agent tools is gated.
#[derive(Clone, Copy, Debug)]
pub enum CallbackToolGate {
    /// It only reads what the calling session may already read.
    Read,
    /// It acts, gated by the session's level alone.
    Level,
    /// It starts the workflow its arguments name, read by `workflow_id_of`, which answers `None`
    /// for arguments that name none.
    WorkflowStart {
        /// Reads the workflow a call's arguments name.
        workflow_id_of: fn(&Map<String, Value>) -> Option<WorkflowDefinitionId>,
    },
}

/// Every agent tool's gate by the tool's name, collected from each tool's own declaration; a tool
/// missing here is refused by the approval seam.
pub fn gates_by_tool() -> HashMap<String, CallbackToolGate> {
    session::TOOLS
        .iter()
        .map(|tool| (tool.description.name.to_owned(), tool.gate))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{CallbackToolGate, gates_by_tool};
    use crate::tools::session::{group, read, stop};

    #[test]
    fn destructive_tools_require_the_callers_permission_level() {
        let gates = gates_by_tool();
        assert!(matches!(
            gates.get(group::DESCRIPTION.name),
            Some(CallbackToolGate::Level)
        ));
        assert!(matches!(
            gates.get(stop::DESCRIPTION.name),
            Some(CallbackToolGate::Level)
        ));
        assert!(matches!(
            gates.get(read::DESCRIPTION.name),
            Some(CallbackToolGate::Read)
        ));
    }
}
