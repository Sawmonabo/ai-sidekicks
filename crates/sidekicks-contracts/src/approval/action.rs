//! What an approval ask would do and to what, whole, as the approval card shows it in its
//! fixed-width block.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::tool_call::ToolCallActionKind;

/// What an ask would do and to what, each target whole as the driver read it from the provider's
/// ask.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovalAction {
    /// What it would do.
    pub kind: ToolCallActionKind,
    /// What it would do it to, never cut, joined or trimmed: the command line, the input, the path
    /// read, the address reached, or its host where the provider sent no address, or the tool's
    /// name as the one entry; each path a file change touches as an entry of its own; a search's
    /// pattern, then the folder it searches where the provider named one.
    pub targets: Vec<String>,
}
