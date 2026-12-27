//! One tool call as its provider names it: the id its activity rows, approvals and child runs
//! share, and what the call does and to what, which a standing rule names by its kind.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::IntoStaticStr;

use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::free_form_string::FILE_PATH_MAX_LEN;
use crate::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::True;
use crate::wire::integer::SafeInt;
use crate::wire::text::{FreeFormText, branded_free_form_text};

branded_free_form_text! {
    /// A provider's id of one tool call.
    pub struct ToolCallId(PROVIDER_WIRE_HANDLE_MAX_LEN);
}

/// What a tool call does, without its subject: run a command, send input to the running command
/// the call names, change files, read one file or folder, search for a pattern, reach a host, or
/// call a tool none of those covers. A standing rule names the kind it covers, spelled as here.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, IntoStaticStr,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum ToolCallActionKind {
    /// Run a command.
    Command,
    /// Send input to the running command the call names.
    CommandInput,
    /// Change files.
    FileChange,
    /// Read one file or folder.
    FileRead,
    /// Search files or the web for a pattern or a query.
    Search,
    /// Reach a host.
    Network,
    /// Call a tool none of the others covers.
    Tool,
}

/// Icon family for a daemon tool. This display hint never grants access to a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AppToolFamily {
    /// A call between sessions.
    Session,
    /// A browser operation.
    Browser,
    /// A workflow operation.
    Workflow,
}

/// What one tool call does and to what, read by its provider's driver from the call's own input:
/// the command line, the input, a file's path, the pattern or query, the host, or the tool's own
/// name for the open kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolCallAction {
    /// What it does.
    pub kind: ToolCallActionKind,
    /// What it does it to, cut to the field's cap; absent while the provider has not named it,
    /// as a search whose query the provider names only when the call ends.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<FILE_PATH_MAX_LEN>")]
    pub subject: Option<FreeFormText<FILE_PATH_MAX_LEN>>,
    /// A file's first line, when named by the provider.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub line: Option<SafeInt<1>>,
    /// A one-based column on that line.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub column: Option<SafeInt<1>>,
    /// The edited cell's own identifier, only when confirmed by the notebook result.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub notebook_cell_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The daemon tool's icon family, separate from its name and the provider's identifier.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AppToolFamily")]
    pub app_tool_family: Option<AppToolFamily>,
    /// The provider identified an MCP invocation before its hook supplied the server.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub mcp_server_pending: Option<True>,
}

/// The TypeScript module of a provider's tool call.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/tool-call",
    doc: "One tool call as its provider names it: the id its activity rows, approvals and child \
          runs share, and what the call does and to what, which a standing rule names by its \
          kind.",
    definitions: &[
        Definition::read::<ToolCallId>(),
        Definition::read::<ToolCallActionKind>(),
        Definition::read::<AppToolFamily>(),
        Definition::read::<ToolCallAction>(),
    ],
    constants: &[],
    method_tables: &[],
};
