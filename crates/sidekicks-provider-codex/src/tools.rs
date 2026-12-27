//! Per-tool metadata for the Codex driver, its only source of a tool's idempotency class (whether
//! a call may safely be repeated, shown per tool on Settings › MCP servers), and its readers of
//! MCP server status.
//!
//! Tool names are `ThreadItem.type` arms: `codex app-server` publishes no list of model-facing
//! tool names, and that type is all the daemon observes. The mutating tools close to the
//! conservative floor on purpose, and no built-in is `compensable`, which needs a remote honoring
//! a client idempotency key. Left out: `mcpToolCall` and `dynamicToolCall` (their classes come
//! from the MCP floor and the session registry), `subAgentActivity`, and the message and lifecycle
//! arms.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerStatus;
use sidekicks_contracts::provider::driver::tools::{IdempotencyClass, ProviderToolMetadata};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::agent_run::{AgentSettings, is_task_control};
use sidekicks_provider::driver::agent_tools::AgentToolTarget;
use sidekicks_provider::driver::callback_tool::BridgeScope;
use sidekicks_provider::driver::mcp_server::status::{
    McpListedTool, McpServerReading, McpServerStatusIngestRejection, McpServerStatusIngestResult,
    bound_mcp_server_status_emission,
};
use sidekicks_std::mutex_lock::lock;

use crate::app_server_protocol::{
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, COMMAND_EXECUTION_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE,
    IMAGE_GENERATION_ITEM_TYPE, IMAGE_VIEW_ITEM_TYPE, SLEEP_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};

/// The shell tool's model-facing name. At its hooks Codex calls it `Bash`.
pub(crate) const CODEX_COMMAND_TOOL: &str = "exec_command";

/// The patch tool's name at the model and at its hooks.
pub(crate) const CODEX_PATCH_TOOL: &str = "apply_patch";

/// The hosted search tool and its config key.
pub(crate) const CODEX_WEB_SEARCH_TOOL: &str = "web_search";

/// Codex's own model-facing tools, in the names a person picks for an agent's allowlist, each with
/// the shared word for the tool that the picker draws: the command tool the model calls as
/// `exec_command`, the patch tool, which reads as an edit whatever kinds of change it mixes, and
/// the hosted web search.
pub(super) const CODEX_BUILT_IN_TOOLS: [(&str, &str); 3] = [
    (CODEX_COMMAND_TOOL, "Command"),
    (CODEX_PATCH_TOOL, "Edit"),
    (CODEX_WEB_SEARCH_TOOL, "WebSearch"),
];

/// The explicit tool list for a turn. Provider defaults have no list at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexToolAccess(Arc<HashSet<String>>);

impl CodexToolAccess {
    /// The agent's saved selection when its conversation opened.
    pub(crate) fn for_agent(agent: &AgentSettings) -> Option<Self> {
        let tools = agent.tool_allowlist.as_ref()?;
        Some(Self(Arc::new(
            tools.iter().map(|tool| tool.as_str().to_owned()).collect(),
        )))
    }

    /// The grants shared by the helper's role and its hook checks.
    pub(crate) fn for_helper(
        definition: &sidekicks_provider::driver::session_control::SubagentDefinition,
    ) -> Option<Self> {
        let tools = definition.tools.as_ref()?;
        Some(Self(Arc::new(tools.iter().cloned().collect())))
    }

    /// Authorize the destination on the authenticated route, including on a delayed call.
    pub(crate) fn permits(&self, target: &AgentToolTarget) -> bool {
        match target {
            AgentToolTarget::Callback(name) => is_task_control(name) || !self.denies(name),
            AgentToolTarget::Page => false,
            AgentToolTarget::Server(binding) => !self.denies(binding.server_name().as_str()),
        }
    }

    /// Capture only this turn's own capabilities. A switched or replaced
    /// declaration cannot authorize a server after an approval wait.
    pub(crate) fn bridge_scope(&self, proxy: &Arc<crate::mcp::proxy::CodexProxy>) -> BridgeScope {
        let bindings = lock(&proxy.bindings).values().cloned().collect::<Vec<_>>();
        let servers = bindings
            .into_iter()
            .filter(|binding| {
                self.permits(&AgentToolTarget::Server(binding.clone())) && proxy.admits(binding)
            })
            .collect();
        let original = Arc::downgrade(proxy);
        BridgeScope::new(
            &crate::DESCRIPTOR,
            |name| !self.denies(name),
            self.0.iter().cloned(),
            servers,
            move |binding| {
                original
                    .upgrade()
                    .is_some_and(|proxy| proxy.admits(binding))
            },
        )
    }

    /// Tells the model which built-ins are unavailable, including tools Codex still advertises.
    pub(crate) fn add_to_instructions(&self, instructions: &mut String) {
        let missing = CODEX_BUILT_IN_TOOLS
            .into_iter()
            .filter_map(|(name, _)| self.denies(name).then_some(name))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str("Do not call these tools, which are unavailable to this agent: ");
            instructions.push_str(&missing.join(", "));
            instructions.push('.');
        }
    }

    /// Names come from the tool catalog or the original declaration, never a parsed alias.
    pub(crate) fn denies(&self, name: &str) -> bool {
        !self.0.contains(name)
    }
}

/// The shared word of each tool handled instead by a different built-in.
pub(super) const TOOL_STAND_INS: &[(&str, &str)] = &[
    ("Read", "Command"),
    ("Write", "Edit"),
    ("ListFiles", "Command"),
    ("Search", "Command"),
];

/// The declared tools, in the order the catalog lists them.
const CODEX_TOOL_DECLARATIONS: [CodexToolDeclaration; 7] = [
    // The floor: an arbitrary shell command with an undeclared effect, and no dedupe handle for
    // a repeated call.
    CodexToolDeclaration {
        name: COMMAND_EXECUTION_ITEM_TYPE,
        idempotency_class: IdempotencyClass::ManualReconcileOnly,
        description: "Executes a shell command in the thread's working directory.",
    },
    // The floor: applying an applied patch again corrupts the working tree.
    CodexToolDeclaration {
        name: FILE_CHANGE_ITEM_TYPE,
        idempotency_class: IdempotencyClass::ManualReconcileOnly,
        description: "Applies file creations, edits, and deletions to the working tree.",
    },
    // The floor: a repeat duplicates another agent's run and its downstream effect.
    CodexToolDeclaration {
        name: COLLAB_AGENT_TOOL_CALL_ITEM_TYPE,
        idempotency_class: IdempotencyClass::ManualReconcileOnly,
        description: "Spawns, messages, resumes, waits on, or closes a peer agent thread.",
    },
    // The floor: a billable remote generation whose repeat yields a different artifact.
    CodexToolDeclaration {
        name: IMAGE_GENERATION_ITEM_TYPE,
        idempotency_class: IdempotencyClass::ManualReconcileOnly,
        description: "Generates an image through the provider's remote model.",
    },
    // A read-only query against an external index; a repeat changes nothing.
    CodexToolDeclaration {
        name: WEB_SEARCH_ITEM_TYPE,
        idempotency_class: IdempotencyClass::Idempotent,
        description: "Runs a read-only web search and returns results to the model.",
    },
    // A pure read of a file into the model's context.
    CodexToolDeclaration {
        name: IMAGE_VIEW_ITEM_TYPE,
        idempotency_class: IdempotencyClass::Idempotent,
        description: "Reads an image file at a path into the model's context.",
    },
    // A wall-clock delay with no effect; a repeat costs time and nothing else.
    CodexToolDeclaration {
        name: SLEEP_ITEM_TYPE,
        idempotency_class: IdempotencyClass::Idempotent,
        description: "Pauses the turn for a fixed duration.",
    },
];

/// One tool the driver declares a class for. The description is required: the person reconciling
/// a halted receipt reads it.
struct CodexToolDeclaration {
    name: &'static str,
    idempotency_class: IdempotencyClass,
    description: &'static str,
}

/// The fully classified tool list, a fresh copy per call since the capabilities answer owns it.
pub(crate) fn codex_tool_metadata() -> Vec<ProviderToolMetadata> {
    CODEX_TOOL_DECLARATIONS
        .iter()
        .map(|declaration| ProviderToolMetadata {
            name: FreeFormText::new(declaration.name.to_owned())
                .expect("a declared tool name is a short word"),
            idempotency_class: declaration.idempotency_class,
            description: Some(
                FreeFormText::new(declaration.description.to_owned())
                    .expect("a declared tool description is one short sentence"),
            ),
        })
        .collect()
}

/// Reads `mcpServerStatus/list` rows into bounded readings; a value that is not an array yields
/// one rejection, and each row that is not an object another. A `null` `runtimeStatus` reads
/// `NeedsAuth` only for `authStatus` `notLoggedIn`, else `Unknown`. A row carries no error text
/// for its status (its `toolsError` is about its tools); its `tools` map, where it sends one, gives
/// its tools, each with its own name, title, description and approval hints.
pub(crate) fn normalize_codex_mcp_server_status_list(
    raw_rows: &Value,
) -> McpServerStatusIngestResult {
    let mut result = McpServerStatusIngestResult::default();
    let Some(rows) = raw_rows.as_array() else {
        result.rejections.push(McpServerStatusIngestRejection {
            reason: "mcpServerStatus/list data is not an array; census skipped for this read."
                .to_owned(),
        });
        return result;
    };
    for row in rows {
        let Some(row) = row.as_object() else {
            result.rejections.push(McpServerStatusIngestRejection {
                reason: "mcpServerStatus/list row is not an object; row skipped.".to_owned(),
            });
            continue;
        };
        let reading = server_reading(row);
        ingest_mcp_server_status(
            &mut result,
            row.get("name").unwrap_or(&Value::Null),
            reading,
            &Value::Null,
            row.get("tools")
                .and_then(Value::as_object)
                .map(|tools| tools.values().filter_map(listed_tool).collect()),
        );
    }
    result
}

/// Reads the connection verdict shared by every app of the same catalog.
pub(crate) fn server_reading(row: &serde_json::Map<String, Value>) -> McpServerReading {
    match row.get("runtimeStatus").and_then(Value::as_str) {
        Some(runtime_status) => read_codex_connection_status(runtime_status),
        None if row.get("authStatus").and_then(Value::as_str) == Some("notLoggedIn") => {
            McpServerReading::Observed(McpServerStatus::NeedsAuth)
        }
        None => McpServerReading::Observed(McpServerStatus::Unknown),
    }
}

/// Binds a tool listing to the wire limits, retaining the provider's approval hints.
pub(crate) fn listed_tool(tool: &Value) -> Option<McpListedTool> {
    let text_of = |member: &str| tool.get(member).and_then(Value::as_str);
    let annotations = tool.get("annotations").filter(|hints| hints.is_object());
    McpListedTool::bound(
        text_of("name")?.to_owned(),
        text_of("title"),
        annotations
            .and_then(|hints| hints.get("title"))
            .and_then(Value::as_str),
        text_of("description"),
        annotations
            .and_then(|hints| serde::Deserialize::deserialize(hints).ok())
            .unwrap_or_default(),
    )
}

/// Reads one `mcpServer/startupStatus/updated` notification into a bounded reading with its
/// `error` text; a `failed` startup for `reauthenticationRequired` reads `NeedsAuth`, the one
/// state a person can fix.
pub(crate) fn normalize_codex_mcp_server_status_notification(
    raw_notification: &Value,
) -> McpServerStatusIngestResult {
    let mut result = McpServerStatusIngestResult::default();
    let Some(notification) = raw_notification.as_object() else {
        result.rejections.push(McpServerStatusIngestRejection {
            reason: "mcpServer/startupStatus/updated payload is not an object; update skipped."
                .to_owned(),
        });
        return result;
    };
    let status = match notification.get("status").and_then(Value::as_str) {
        Some(state) => read_codex_startup_state(state),
        None => McpServerStatus::Unknown,
    };
    let needs_sign_in = notification.get("failureReason").and_then(Value::as_str)
        == Some("reauthenticationRequired");
    let status = if status == McpServerStatus::Failed && needs_sign_in {
        McpServerStatus::NeedsAuth
    } else {
        status
    };
    ingest_mcp_server_status(
        &mut result,
        notification.get("name").unwrap_or(&Value::Null),
        McpServerReading::Observed(status),
        notification.get("error").unwrap_or(&Value::Null),
        // A startup names no tools.
        None,
    );
    result
}

/// `McpServerConnectionStatus` as a reading; an unlisted word is `Unknown`. `cancelled` is
/// `Failed` (startup ended without a connection); `disabled` is the server switched off for this
/// conversation, not a status.
fn read_codex_connection_status(status: &str) -> McpServerReading {
    match status {
        "notStarted" | "starting" => McpServerReading::Observed(McpServerStatus::Starting),
        "connected" => McpServerReading::Observed(McpServerStatus::Connected),
        "authenticationRequired" => McpServerReading::Observed(McpServerStatus::NeedsAuth),
        "failed" | "cancelled" => McpServerReading::Observed(McpServerStatus::Failed),
        "disabled" => McpServerReading::SwitchedOff,
        _ => McpServerReading::Observed(McpServerStatus::Unknown),
    }
}

/// `McpServerStartupState` (the startup notification's `status`) as the unified status; the
/// startup states hold no switched-off one.
fn read_codex_startup_state(state: &str) -> McpServerStatus {
    match state {
        "starting" => McpServerStatus::Starting,
        "ready" => McpServerStatus::Connected,
        "failed" | "cancelled" => McpServerStatus::Failed,
        _ => McpServerStatus::Unknown,
    }
}

fn ingest_mcp_server_status(
    result: &mut McpServerStatusIngestResult,
    server_name: &Value,
    reading: McpServerReading,
    raw_failure_text: &Value,
    tools: Option<Vec<McpListedTool>>,
) {
    match bound_mcp_server_status_emission(server_name, reading, raw_failure_text, tools) {
        Ok(emission) => result.emissions.push(emission),
        Err(rejection) => result.rejections.push(rejection),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sidekicks_contracts::mcp::server::McpToolDescription;

    use super::normalize_codex_mcp_server_status_list;

    // A status row's tools each read their own description, and a tool with none reads none.
    // Killed by the description read dropped and by one tool's description given to another.
    #[test]
    fn a_status_rows_tools_each_read_their_own_description() {
        let listed = normalize_codex_mcp_server_status_list(&json!([{
            "name": "docs",
            "runtimeStatus": "connected",
            "tools": {
                "search": {"name": "search", "description": "Searches the docs", "inputSchema": {}},
                "delete": {"name": "delete", "inputSchema": {}}
            }
        }]));

        let [emission] = listed.emissions.as_slice() else {
            panic!("one reading: {listed:?}");
        };
        let mut tools: Vec<(&str, Option<&str>)> = emission
            .tools
            .iter()
            .flatten()
            .map(|tool| {
                (
                    tool.name.as_str(),
                    tool.description.as_ref().map(McpToolDescription::as_str),
                )
            })
            .collect();
        // The map's order is no order of Codex's.
        tools.sort_unstable();
        assert_eq!(
            tools,
            [("delete", None), ("search", Some("Searches the docs"))]
        );
    }
}
