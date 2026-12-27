//! What an approval ask would do and to what, whole, as the approval card shows it in its
//! fixed-width block.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::mcp::server::McpServerBindingRef;
use crate::provider::tool_call::ToolCallActionKind;
use crate::wire::text::FreeFormText;

/// How a provider asks for a corrected subject when it must decline the original call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalEditFollowUp {
    /// The provider must authorize the new call independently.
    CheckAgain,
    /// One exact match on the original turn may use the approved correction.
    MatchApproved,
}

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
    /// The tool word used in the transcript. The literal target still governs authorization.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub tool_word: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The binding reported for this tool call. Absent for tools outside server governance.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "McpServerBindingRef")]
    pub tool_server: Option<McpServerBindingRef>,
}
