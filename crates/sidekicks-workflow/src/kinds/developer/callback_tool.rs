//! An app tool supplies an agent edge. It has no main inputs and never runs on its own.

use serde_json::json;
use sidekicks_contracts::workflow::kind::WORKFLOW_NODE_KIND_NAMES;

use crate::kinds::{NodeKind, PassThroughExecutor};

/// A tool from the session's callback catalog.
pub(crate) const KIND: &str = "developer.callbackTool";

/// The required parameter holding the callback name.
pub(crate) const TOOL_PARAM: &str = "tool";

/// The callback name selects the same tool the agent editor offers.
pub(super) fn kind() -> NodeKind {
    let (_, name) = WORKFLOW_NODE_KIND_NAMES
        .iter()
        .find(|(key, _)| *key == KIND)
        .expect("the app tool has a catalog name");
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind": KIND, "version": 1, "category": "developer", "displayName": name,
            "description": "One of the app's own tools, callable by a sidekick.", "icon": "wrench",
            "params": [
                {"id": TOOL_PARAM, "label": "Tool", "type": "callbackTool", "required": true}
            ],
            "inputs": [],
            "outputs": [{"id": "outputs/tool/0", "type": "tool", "label": "tool"}],
            "outputsDeriveFromParams": false,
            "capabilities": {
                "cancelable": false, "resumable": false, "sideEffects": "none", "repository": false
            }
        }))
        .expect("the app tool spec reads"),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(PassThroughExecutor),
    }
}
