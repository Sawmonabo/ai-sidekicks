//! The `hooks` table a Codex conversation's `config` carries: each hook row, and the trust record
//! that lets it run. A start's `config` is the conversation's session-flags layer, so each row is
//! keyed by that layer, its event and its position, and trusted under the hash Codex takes of it,
//! with nothing written to the home's own config. The daemon's own rows call the tools on its
//! hooks entry, one per event it answers.

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;

use crate::hooks::server::{CodexHook, CodexHookEvent};
use crate::service::command_line::CODEX_HOOK_TIMEOUT;

/// The config key of a conversation's hook rows and their trust records.
pub(crate) const HOOKS_KEY: &str = "hooks";

/// Where in the `hooks` table each row's trust record sits, by the row's key.
const HOOK_STATE_MEMBER: &str = "state";

/// How Codex names the session-flags layer in a hook's key on macOS and Linux.
const SESSION_FLAGS_KEY_SOURCE: &str = "/<session-flags>/config.toml";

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

/// Only the attempt's identity crosses the hook, never the request or its answer.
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

/// The daemon's own rows: per event it answers, one `mcp_tool` row calling that event's tool on
/// the hooks entry, its template naming only text placeholders, so the row's hash holds no number
/// but its timeout, which Codex writes as the daemon does.
pub(crate) fn codex_daemon_hook_rows() -> Vec<CodexHookRow> {
    CodexHook::ALL
        .into_iter()
        .map(|event| {
            let members = match event {
                CodexHook::Tool(_) => TOOL_EVENT_MEMBERS.as_slice(),
                CodexHook::SubagentStop => &["hook_event_name", "session_id", "agent_id"],
                CodexHook::Stop => &["hook_event_name", "session_id", "turn_id"],
                CodexHook::PreModelRequest | CodexHook::PostModelRequest => {
                    REQUEST_EVENT_MEMBERS.as_slice()
                }
            };
            let mut input: Map<String, Value> = members
                .iter()
                .map(|member| ((*member).to_owned(), Value::from(format!("${{{member}}}"))))
                .collect();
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
    /// The rows to send on this thread and require Codex to list as trusted.
    pub(crate) fn hook_rows(&self, has_daemon: bool) -> Vec<CodexHookRow> {
        let mut rows = if has_daemon {
            codex_daemon_hook_rows()
        } else {
            Vec::new()
        };
        if let Some(hooks) = &self.agent_hooks {
            // Agent command hooks remain native. A saved handler that calls our server
            // needs the same admission as the daemon's own rows.
            rows.extend(
                hooks
                    .rows
                    .iter()
                    .filter(|row| {
                        has_daemon
                            || row.handler.get("server").and_then(Value::as_str)
                                != Some(DAEMON_HOOKS_TOOL_SERVER_NAME)
                    })
                    .cloned(),
            );
        }
        rows
    }
}

// A PascalCase event name appears in snake_case in both parts of the trust record.
fn event_label(event: &str) -> String {
    let mut label = String::with_capacity(event.len());
    for letter in event.chars() {
        if !label.is_empty() && letter.is_ascii_uppercase() {
            label.push('_');
        }
        label.push(letter.to_ascii_lowercase());
    }
    label
}

/// An opened route can be absent from the table after Codex applies the account's policy.
pub(crate) fn sends_codex_daemon_hook_rows(servers: &Map<String, Value>) -> bool {
    servers
        .get(DAEMON_HOOKS_TOOL_SERVER_NAME)
        .and_then(|entry| entry.get(ENTRY_SWITCH_MEMBER))
        .and_then(Value::as_bool)
        == Some(true)
}

/// The `hooks` table for `rows`: each row in a group of its own under its event, in order, and
/// under `state` each row's trust record by its key.
pub(crate) fn compose_codex_hooks_config(rows: &[CodexHookRow]) -> Value {
    let mut table = Map::new();
    let mut state = Map::new();
    for (row, key) in rows.iter().zip(codex_hook_row_keys(rows)) {
        table
            .entry(row.event.as_str())
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("an event's groups are only ever a list")
            .push(compose_group(row));
        state.insert(key, json!({ "trusted_hash": codex_hook_row_hash(row) }));
    }
    table.insert(HOOK_STATE_MEMBER.to_owned(), Value::Object(state));
    Value::Object(table)
}

/// Each of `rows`' keys as Codex keys a row of the session-flags layer, in order: the layer, the
/// event's label, the row's group among its event's and its handler, the group's only one.
pub(crate) fn codex_hook_row_keys(rows: &[CodexHookRow]) -> Vec<String> {
    rows.iter()
        .enumerate()
        .map(|(position, row)| {
            let group = rows[..position]
                .iter()
                .filter(|earlier| earlier.event == row.event)
                .count();
            format!(
                "{SESSION_FLAGS_KEY_SOURCE}:{}:{group}:0",
                event_label(&row.event)
            )
        })
        .collect()
}

// The row's group as the config writes it: its matcher, where set, and its one handler.
fn compose_group(row: &CodexHookRow) -> Value {
    let mut group = json!({ "hooks": [row.handler] });
    if let Some(matcher) = &row.matcher {
        group["matcher"] = Value::from(matcher.as_str());
    }
    group
}

// The hash Codex trusts `row` under: `sha256:` and the hex SHA-256 of the compact JSON of its
// event's label beside its group, every object's members sorted.
fn codex_hook_row_hash(row: &CodexHookRow) -> String {
    let mut identity = compose_group(row);
    // Trust covers the normalized declaration, including defaults the session file can omit.
    if matches!(
        row.event.as_str(),
        "PreModelRequest" | "PostModelRequest" | "UserPromptSubmit" | "Stop" | "Interrupt"
    ) {
        identity
            .as_object_mut()
            .expect("a group is an object")
            .remove("matcher");
    }
    let handler = identity["hooks"][0]
        .as_object_mut()
        .expect("a handler is an object");
    let timeout = handler.get("timeout").and_then(Value::as_u64);
    let seconds = match row.event.as_str() {
        "SessionEnd" | "Interrupt" => timeout.unwrap_or(1).clamp(1, 3),
        _ => timeout.unwrap_or(600).max(1),
    };
    handler.insert("timeout".to_owned(), seconds.into());
    match handler.get("type").and_then(Value::as_str) {
        Some("command") => {
            handler.entry("async").or_insert(Value::Bool(false));
            if handler
                .get("additionalContextLimit")
                .and_then(Value::as_u64)
                == Some(2500)
                || !matches!(
                    row.event.as_str(),
                    "PreToolUse"
                        | "PostToolUse"
                        | "SessionStart"
                        | "UserPromptSubmit"
                        | "SubagentStart"
                )
            {
                handler.remove("additionalContextLimit");
            }
        }
        Some("mcp_tool") => {
            handler.entry("input").or_insert_with(|| json!({}));
        }
        _ => {}
    }
    identity["event_name"] = Value::from(event_label(&row.event));
    identity.sort_all_objects();
    let canonical = serde_json::to_vec(&identity).expect("a JSON value always serializes");
    format!(
        "sha256:{}",
        base16ct::lower::encode_string(&Sha256::digest(canonical))
    )
}
