//! Claude Code's tools: the catalog the driver reports with each tool's idempotency class (whether
//! a call may safely be repeated, shown on Settings › MCP servers), the built-in tools a person
//! picks for an agent, and the MCP server readings `system/init` and the `mcp_status` answer
//! report.
//!
//! Only pure reads of local state are `idempotent`; a wrongly permissive class tells the person a
//! repeat is safe when it is not. No entry is `compensable` (no built-in tool accepts a dedupe key)
//! or carries a description (that column holds the provider's own).

use serde_json::Value;
use sidekicks_contracts::mcp::server::McpServerStatus;
use sidekicks_contracts::provider::driver::tools::{IdempotencyClass, ProviderToolMetadata};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusIngestRejection, McpServerStatusIngestResult,
    bound_mcp_server_status_emission,
};

use crate::session::transport::mcp_status::{ClaudeMcpServerStatus, ClaudeMcpStatusReply};

/// The tools Claude Code carries itself, in its own names, each with the shared word for the tool
/// that the allowlist picker draws. Apart from the catalog, which names what a transcript reports.
pub(super) const CLAUDE_BUILT_IN_TOOLS: [(&str, &str); 9] = [
    ("Read", "Read"),
    ("Edit", "Edit"),
    ("Write", "Write"),
    ("Bash", "Command"),
    ("Glob", "ListFiles"),
    ("Grep", "Search"),
    ("WebFetch", "WebFetch"),
    ("WebSearch", "WebSearch"),
    ("Agent", "Agent"),
];

// Each tool a transcript reports and its class. A tool the daemon cannot establish a repeat is
// safe for takes the default class, `manualReconcileOnly`.
const CLAUDE_TOOL_DECLARATIONS: [(&str, IdempotencyClass); 11] = [
    // Pure local reads: nothing observable changes, so a repeated call is safe.
    ("Read", IdempotencyClass::Idempotent),
    ("Glob", IdempotencyClass::Idempotent),
    ("Grep", IdempotencyClass::Idempotent),
    ("Bash", IdempotencyClass::ManualReconcileOnly),
    ("Write", IdempotencyClass::ManualReconcileOnly),
    ("Edit", IdempotencyClass::ManualReconcileOnly),
    ("NotebookEdit", IdempotencyClass::ManualReconcileOnly),
    ("WebFetch", IdempotencyClass::ManualReconcileOnly),
    ("WebSearch", IdempotencyClass::ManualReconcileOnly),
    ("TodoWrite", IdempotencyClass::ManualReconcileOnly),
    ("Agent", IdempotencyClass::ManualReconcileOnly),
];

/// The tool catalog the driver's capabilities report, each tool with its idempotency class.
pub(crate) fn claude_tool_metadata() -> Vec<ProviderToolMetadata> {
    CLAUDE_TOOL_DECLARATIONS
        .iter()
        .map(|&(name, idempotency_class)| ProviderToolMetadata {
            name: FreeFormText::new(name.to_owned())
                .expect("a catalog tool name is short, non-blank text"),
            idempotency_class,
            description: None,
        })
        .collect()
}

/// Reads the `system/init` frame's `mcp_servers` list as one reading per server, each with the
/// row's `error` text where it has one. A list that is not an array is one rejection with no
/// emissions, and a row that is not an object, or whose name fails the wire bound, is one
/// rejection; the rest are emitted.
pub(crate) fn normalize_claude_mcp_server_init_census(
    raw_servers: &Value,
) -> McpServerStatusIngestResult {
    let Some(raw_servers) = raw_servers.as_array() else {
        return McpServerStatusIngestResult {
            emissions: Vec::new(),
            rejections: vec![McpServerStatusIngestRejection {
                reason: "Claude Code's MCP server list is not an array; census skipped for this \
                         session."
                    .to_owned(),
            }],
        };
    };
    let mut result = McpServerStatusIngestResult::default();
    for raw_server in raw_servers {
        let Some(row) = raw_server.as_object() else {
            result.rejections.push(McpServerStatusIngestRejection {
                reason: "Claude Code's MCP server row is not an object; row skipped.".to_owned(),
            });
            continue;
        };
        let reading = map_claude_status_token(row.get("status").unwrap_or(&Value::Null));
        match bound_mcp_server_status_emission(
            row.get("name").unwrap_or(&Value::Null),
            reading,
            row.get("error").unwrap_or(&Value::Null),
            // The list names no tools.
            None,
        ) {
            Ok(emission) => result.emissions.push(emission),
            Err(rejection) => result.rejections.push(rejection),
        }
    }
    result
}

/// Reads an `mcp_status` answer's rows as one reading per server, each with its sanitized error
/// text and its tools, with their descriptions, where the row lists them; `None` for an answer
/// that carries no list. A row whose name fails the wire bound is one rejection; the rest are
/// emitted.
pub(crate) fn normalize_claude_mcp_status_reply(
    reply: &ClaudeMcpStatusReply,
) -> Option<McpServerStatusIngestResult> {
    let rows = &reply.servers.as_ref()?.0;
    let mut result = McpServerStatusIngestResult::default();
    for row in rows {
        let text_of = |text: &Option<String>| text.clone().map_or(Value::Null, Value::String);
        match bound_mcp_server_status_emission(
            &text_of(&row.name),
            claude_mcp_server_reading(row.status),
            &text_of(&row.error),
            row.tools.is_some().then(|| row.listed_tools()),
        ) {
            Ok(emission) => result.emissions.push(emission),
            Err(rejection) => result.rejections.push(rejection),
        }
    }
    Some(result)
}
// The reading of one status Claude Code sent for a server, the one map the `system/init` list and
// the `mcp_status` answer share: `disabled` is the server switched off for the project, not a
// status, and a status that is none of the five words (`None`) reads as `unknown`.
fn claude_mcp_server_reading(status: Option<ClaudeMcpServerStatus>) -> McpServerReading {
    match status {
        Some(ClaudeMcpServerStatus::Connected) => {
            McpServerReading::Observed(McpServerStatus::Connected)
        }
        Some(ClaudeMcpServerStatus::Failed) => McpServerReading::Observed(McpServerStatus::Failed),
        Some(ClaudeMcpServerStatus::NeedsAuth) => {
            McpServerReading::Observed(McpServerStatus::NeedsAuth)
        }
        Some(ClaudeMcpServerStatus::Pending) => {
            McpServerReading::Observed(McpServerStatus::Starting)
        }
        Some(ClaudeMcpServerStatus::Disabled) => McpServerReading::SwitchedOff,
        None => McpServerReading::Observed(McpServerStatus::Unknown),
    }
}

// A raw status word's reading; a value that is not text reads as `unknown`.
fn map_claude_status_token(raw_token: &Value) -> McpServerReading {
    claude_mcp_server_reading(
        raw_token
            .as_str()
            .and_then(ClaudeMcpServerStatus::from_word),
    )
}
