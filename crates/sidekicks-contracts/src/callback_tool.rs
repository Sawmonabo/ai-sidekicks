//! The daemon's callback tools as the allowlist picker reads them. The catalog is the machine's
//! own (the editor has no session) and fixed: names come from the daemon's own registrations,
//! never from provider output.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::ToolName;
use crate::mcp::server::McpServerBindingRef;
use crate::method::methods;
use crate::provider::driver::length_limits::{
    PROVIDER_TOOL_DESCRIPTION_MAX_LEN, PROVIDER_TOOL_NAME_MAX_LEN,
};
use crate::provider::id::ProviderId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire;
use crate::wire::record::Record;
use crate::wire::text::{BoundedText, FreeFormText};

/// Invokes a page tool named in the request.
pub const BROWSER_CALL_PAGE_TOOL: &str = "browser_call_page_tool";

/// One callback tool. `name` is the name a provider sees; `label` is the words a person reads, the
/// one label the picker and the transcript both draw, and a tool without one is drawn as its name
/// in `PascalCase`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CallbackToolEntry {
    /// The name a provider sees.
    pub name: FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>,
    /// File spelling for each provider offering this callback. Portable definitions use `name`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Record<ProviderId, ToolName>")]
    pub provider_selectors: Option<Record<ProviderId, ToolName>>,
    /// The words a person reads.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>")]
    pub label: Option<FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>>,
    /// What the tool does.
    pub description: BoundedText<0, PROVIDER_TOOL_DESCRIPTION_MAX_LEN>,
}

/// The editor's current bindings and inventory identities. These describe choices only.
/// Session startup resolves actual registrations independently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentToolContext {
    /// Supported bindings, empty before a provider is picked.
    pub providers: Vec<ProviderId>,
    /// The provider whose file syntax applies, even for an imported definition.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub native_provider: Option<ProviderId>,
    /// Names from the saved definition, for identifying entries outside the inventory.
    pub saved: Vec<ToolName>,
    /// Whether every server source answered.
    pub servers_complete: bool,
    /// Identities only, without server configuration or credentials.
    #[garde(dive)]
    pub servers: Vec<McpServerBindingRef>,
}

/// Plain catalog consumers do not request the editor's provider-specific selections.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
pub struct AgentCallbackToolListRequest {
    /// The definition being edited, when asking for allowlist choices.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "AgentToolContext")]
    #[garde(dive)]
    pub definition: Option<AgentToolContext>,
}

/// Whether the catalog can identify the full effect of adding this grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AgentToolStanding {
    /// The sources that determine the grant answered.
    Available,
    /// A missing source could change the meaning of this spelling.
    Incomplete,
    /// A saved spelling outside this catalog. Keep it until explicitly removed.
    Saved,
}

/// One selectable grant, including every effect of the same spelling on other bindings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentToolChoice {
    /// A saved spelling can still be removed while a read is incomplete.
    pub standing: AgentToolStanding,
    /// The exact value to store.
    pub selector: ToolName,
    /// A second spelling that already grants the same whole server in a native file.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "ToolName")]
    pub alternate: Option<ToolName>,
    /// The choice caption without any transport qualification.
    pub label: String,
    /// The built-in group, when this is one provider's own tool.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "ProviderId")]
    pub provider: Option<ProviderId>,
    /// The callback whose description belongs with this choice.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "ToolName")]
    pub callback: Option<ToolName>,
}

/// The daemon's callback tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentCallbackToolListResponse {
    /// The tools.
    pub tools: Vec<CallbackToolEntry>,
    /// Selectable names for the requested definition, omitted for other callers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "wire::present"
    )]
    #[schemars(with = "Vec<AgentToolChoice>")]
    pub choices: Option<Vec<AgentToolChoice>>,
}

methods! {
    /// The `agent.callbackTool.*` methods.
    pub const CALLBACK_TOOL_METHOD_DESCRIPTORS = [
        /// Lists the daemon's callback tools for the allowlist picker.
        AgentCallbackToolList = query "agent.callbackTool.list" {
            mutating: false,
            params: AgentCallbackToolListRequest,
            result: AgentCallbackToolListResponse,
            refusals: [],
        },
    ];
}

/// The TypeScript module of the callback tools.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "callback-tool",
    doc: "The daemon's callback tools as the allowlist picker reads them.",
    definitions: &[
        Definition::read::<CallbackToolEntry>(),
        Definition::read::<AgentToolContext>(),
        Definition::read::<AgentToolStanding>(),
        Definition::read::<AgentToolChoice>(),
        Definition::read::<AgentCallbackToolListRequest>(),
        Definition::read::<AgentCallbackToolListResponse>(),
    ],
    constants: &[],
    method_tables: &[&CALLBACK_TOOL_METHOD_DESCRIPTORS],
};
