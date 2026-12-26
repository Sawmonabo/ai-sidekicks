//! The exact declarations sent to Codex for one conversation. The service obtains their
//! identities from Codex before attaching any trust records.

use serde_json::{Map, Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::driver::session_control::SubagentPolicy;
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;

use crate::hooks::command::shared_event;
use crate::hooks::server::{CodexHook, CodexHookEvent};
use crate::service::command_line::CODEX_HOOK_TIMEOUT;
use crate::session::errors::CodexError;

/// The config key of a conversation's hook rows and their trust records.
pub(crate) const HOOKS_KEY: &str = "hooks";

/// The members of a tool event every row's template fills, each from the event member of its own
/// name. Codex fails a row whose template names a member the event lacks, so these are only the
/// ones both tool events always carry.
const TOOL_EVENT_MEMBERS: [&str; 7] = [
    "hook_event_name",
    "session_id",
    "turn_id",
    "tool_name",
    "tool_use_id",
    "tool_input",
    "cwd",
];

/// The identity shared by both hooks. Only the post hook adds the outcome, never the answer.
const REQUEST_EVENT_MEMBERS: [&str; 6] = [
    "kind",
    "hook_event_name",
    "thread_id",
    "turn_id",
    "request_id",
    "attempt_number",
];

/// The member only the post-tool event carries.
const TOOL_RESPONSE_MEMBER: &str = "tool_response";

/// One hook row of a conversation: the event it runs on, the tools it matches and its handler as
/// the config writes it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexHookRow {
    /// The event the row runs on.
    pub(crate) event: String,
    /// The pattern of the tool names it runs on; `None` runs it on every tool.
    pub(crate) matcher: Option<String>,
    /// The row's one handler, `type` among its members.
    pub(crate) handler: Map<String, Value>,
}

/// Only a transport Codex controls can receive an ordinary native tool hook.
pub(crate) enum ToolHookRoute {
    /// The provider's final server name, after collision handling.
    Native(String),
    /// The daemon must complete this call inline on the conversation's own connection.
    Fronted,
}

/// The daemon's own rows: per event it answers, one `mcp_tool` row calling that event's tool on
/// the hooks entry. Only the selected event fields cross the tool boundary.
pub(crate) fn codex_daemon_hook_rows() -> Vec<CodexHookRow> {
    CodexHook::ALL
        .into_iter()
        .map(|event| {
            let members = match event {
                CodexHook::Tool(_) => TOOL_EVENT_MEMBERS.as_slice(),
                CodexHook::SubagentStop => {
                    &["hook_event_name", "session_id", "agent_id", "turn_id"]
                }
                CodexHook::Stop => &["hook_event_name", "session_id", "turn_id"],
                CodexHook::PreModelRequest | CodexHook::PostModelRequest => {
                    REQUEST_EVENT_MEMBERS.as_slice()
                }
            };
            let mut input: Map<String, Value> = members
                .iter()
                .map(|member| ((*member).to_owned(), Value::from(format!("${{{member}}}"))))
                .collect();
            if event == CodexHook::PostModelRequest {
                input.insert("status".to_owned(), Value::from("${status}"));
            }
            if event == CodexHook::Tool(CodexHookEvent::PostToolUse) {
                input.insert(
                    TOOL_RESPONSE_MEMBER.to_owned(),
                    Value::from(format!("${{{TOOL_RESPONSE_MEMBER}}}")),
                );
            }
            let handler = Map::from_iter([
                ("type".to_owned(), Value::from("mcp_tool")),
                (
                    "server".to_owned(),
                    Value::from(DAEMON_HOOKS_TOOL_SERVER_NAME),
                ),
                ("tool".to_owned(), Value::from(event.hook_tool().name)),
                ("input".to_owned(), Value::Object(input)),
                // Longer than any hold, since a hook that times out lets its call through.
                (
                    "timeout".to_owned(),
                    Value::from(CODEX_HOOK_TIMEOUT.as_secs()),
                ),
            ]);
            CodexHookRow {
                event: event.config_name().to_owned(),
                matcher: None,
                handler,
            }
        })
        .collect()
}

impl super::CodexThreadSettings {
    /// Whether the agent names this external server in a saved native hook.
    pub(crate) fn has_tool_hook(&self, name: &McpServerName) -> bool {
        self.agent_hooks.as_ref().is_some_and(|hooks| {
            hooks
                .rows
                .iter()
                .any(|row| row.handler.get("server").and_then(Value::as_str) == Some(name.as_str()))
        })
    }

    /// Translate saved tool hooks through this attempt’s actual binding and wire name.
    /// Only generated gates may call the daemon's private server. Fails if a helper would
    /// inherit a lead-only tool with no way to distinguish the caller.
    pub(crate) fn agent_hook_rows(
        &self,
        servers: &Map<String, Value>,
        resolve: impl Fn(&McpServerName, &McpToolName) -> Option<ToolHookRoute>,
    ) -> Result<Vec<CodexHookRow>, CodexError> {
        let Some(hooks) = &self.agent_hooks else {
            return Ok(Vec::new());
        };
        let rows: Vec<_> = hooks
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                if row.handler.get("type")?.as_str()? != "mcp_tool" {
                    return Some(row.clone());
                }
                let server = row.handler.get("server")?.as_str()?;
                if server == DAEMON_HOOKS_TOOL_SERVER_NAME {
                    return sends_codex_daemon_hook_rows(servers).then(|| row.clone());
                }
                let name = McpServerName::new(server.to_owned()).ok()?;
                let tool = McpToolName::new(row.handler.get("tool")?.as_str()?.to_owned()).ok()?;
                match resolve(&name, &tool)? {
                    ToolHookRoute::Fronted => {
                        sends_codex_daemon_hook_rows(servers).then(|| hooks.fronted_gate(index))
                    }
                    ToolHookRoute::Native(wire) => {
                        let mut saved = row.clone();
                        saved
                            .handler
                            .insert("server".to_owned(), Value::String(wire));
                        Some(saved)
                    }
                }
            })
            .collect();
        if matches!(
            self.effective_helper_policy(),
            Some(SubagentPolicy::Enabled { .. })
        ) {
            check_helper_scope(&rows)?;
        }
        Ok(rows)
    }
}

/// Reject only admitted native tool rows a helper could run without the lead's gate.
/// Codex provides no role matcher on a shared event, and an ad hoc tool call would bypass
/// the server's hook admission checks.
pub(crate) fn check_helper_scope(rows: &[CodexHookRow]) -> Result<(), CodexError> {
    if rows.iter().any(|row| {
        shared_event(&row.event)
            && row.handler.get("type").and_then(Value::as_str) == Some("mcp_tool")
            && row.handler.get("server").and_then(Value::as_str)
                != Some(DAEMON_HOOKS_TOOL_SERVER_NAME)
    }) {
        return Err(CodexError::Driver(
            DomainError::new(
                "Codex can’t limit this tool hook to the lead Sidekick. Turn off helpers \
             or remove the lead’s tool hook.",
                RefusalCode::SessionChangeRefused,
            )
            .into(),
        ));
    }
    Ok(())
}

/// An opened route can be absent from the table after Codex applies the account's policy.
pub(crate) fn sends_codex_daemon_hook_rows(servers: &Map<String, Value>) -> bool {
    servers
        .get(DAEMON_HOOKS_TOOL_SERVER_NAME)
        .and_then(|entry| entry.get(ENTRY_SWITCH_MEMBER))
        .and_then(Value::as_bool)
        == Some(true)
}

/// One group per declaration, preserving the order within each event.
pub(crate) fn compose_codex_hooks_config(rows: &[CodexHookRow]) -> Map<String, Value> {
    let mut table = Map::new();
    for row in rows {
        table
            .entry(row.event.as_str())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("an event's groups are only ever a list")
            .push(compose_group(row));
    }
    table
}

// The row's group as the config writes it: its matcher, where set, and its one handler.
fn compose_group(row: &CodexHookRow) -> Value {
    let mut group = json!({ "hooks": [row.handler] });
    if let Some(matcher) = &row.matcher {
        group["matcher"] = Value::from(matcher.as_str());
    }
    group
}
