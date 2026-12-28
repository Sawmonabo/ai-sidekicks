//! What a tool call does as its rows record it: the kind and the subject a driver reads from its
//! provider's own tool input, cut to the row's field, else the open kind over the tool's own name.

use heck::ToPascalCase as _;
use jiff::Timestamp;
use serde_json::Value;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::{AppToolFamily, ToolCallAction, ToolCallActionKind};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{FreeFormText, is_blank};
use sidekicks_std::text_cut::cut_to_code_points;

use crate::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use crate::port::permission_ask::ProviderAskAction;

/// Wall-clock elapsed time for a known opening and close. A backwards clock gives no duration.
pub fn tool_duration_ms(start: Timestamp, end: Timestamp) -> Option<SafeInt<0>> {
    if end < start {
        return None;
    }
    SafeInt::new(u64::try_from(end.duration_since(start).as_millis()).ok()?)
}

/// File subjects are exact or absent. Other subjects can be shortened to a row's field.
pub fn compose_tool_call_action(kind: ToolCallActionKind, subject: &str) -> Option<ToolCallAction> {
    let subject = match kind {
        ToolCallActionKind::FileRead | ToolCallActionKind::FileChange => subject,
        ToolCallActionKind::Command
        | ToolCallActionKind::CommandInput
        | ToolCallActionKind::Search
        | ToolCallActionKind::Network
        | ToolCallActionKind::Tool => cut_to_code_points(subject, EVENT_FIELD_MAX_LEN),
    };
    FreeFormText::new(subject.to_owned())
        .ok()
        .map(|subject| ToolCallAction {
            kind,
            subject: Some(subject),
            line: None,
            column: None,
            notebook_cell_id: None,
            app_tool_family: None,
            mcp_server_pending: None,
        })
}

/// The icon family of a tool the driver already identified as a daemon call. Use the original
/// tool namespace, never the display word or a server-qualified identifier.
pub fn daemon_tool_family(name: &str) -> Option<AppToolFamily> {
    match name.split_once('_')?.0 {
        "session" => Some(AppToolFamily::Session),
        "browser" => Some(AppToolFamily::Browser),
        "workflow" => Some(AppToolFamily::Workflow),
        _ => None,
    }
}

/// The open kind over the tool's own name, for a call no other kind covers or whose subject no row
/// can hold.
pub fn compose_open_tool_call_action(
    tool_name: &FreeFormText<EVENT_FIELD_MAX_LEN>,
) -> ToolCallAction {
    compose_tool_call_action(ToolCallActionKind::Tool, tool_name.as_str())
        .expect("a tool name fits the subject")
}

/// What a call whose ask would read as `action` does, a change's first file its subject, else the
/// open kind over `tool_name` where that subject is one no row can hold.
pub fn compose_ask_tool_call_action(
    action: &ProviderAskAction,
    tool_name: &FreeFormText<EVENT_FIELD_MAX_LEN>,
) -> ToolCallAction {
    let subject = match action {
        ProviderAskAction::Command { command, .. } => Some(command.as_str()),
        ProviderAskAction::CommandInput { input } => Some(input.as_str()),
        ProviderAskAction::FileChange { paths } => paths.first().map(String::as_str),
        ProviderAskAction::FileRead { path } => Some(path.as_str()),
        ProviderAskAction::Search { pattern, .. } => Some(pattern.as_str()),
        ProviderAskAction::Network { host, .. } => Some(host.as_str()),
        ProviderAskAction::Tool {
            tool_name: asked_tool,
        } => Some(asked_tool.as_str()),
    };
    subject
        .and_then(|subject| compose_tool_call_action(ToolCallActionKind::from(action), subject))
        .unwrap_or_else(|| compose_open_tool_call_action(tool_name))
}

type EventText = FreeFormText<EVENT_FIELD_MAX_LEN>;

/// A qualified provider ID cannot supply the tool's own name.
pub fn is_own_tool_name(name: &str) -> bool {
    !name.starts_with(TOOL_SERVER_TOOL_PREFIX) && !name.contains('\0') && !is_blank(name)
}

/// Keep existing `PascalCase`, including initialisms. Leave qualified IDs without a word.
pub fn tool_word(name: &str) -> Option<EventText> {
    if !is_own_tool_name(name) {
        return None;
    }
    if name.starts_with(char::is_uppercase) && name.chars().all(char::is_alphanumeric) {
        return argument_part(name);
    }
    argument_part(&name.to_pascal_case())
}

/// A field of the tool's heading as sent by the provider, capped to a row's text field.
pub fn argument_part(text: &str) -> Option<EventText> {
    EventText::new(cut_to_code_points(text, EVENT_FIELD_MAX_LEN).to_owned()).ok()
}

/// A tool's arguments in delivered order. Specific actions already carry their own subject.
pub fn tool_argument_summary(
    value: &Value,
) -> Option<BoundedVec<EventText, 1, EVENT_FIELD_MAX_LEN>> {
    fn part(value: &Value) -> Option<EventText> {
        match value {
            Value::Null => None,
            Value::String(text) => argument_part(text),
            Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
                argument_part(&value.to_string())
            }
        }
    }
    let parts = if let Value::Object(entries) = value {
        entries
            .iter()
            .flat_map(|(name, value)| [argument_part(name), part(value)])
            .flatten()
            .take(EVENT_FIELD_MAX_LEN)
            .collect()
    } else {
        part(value).into_iter().collect()
    };
    BoundedVec::new(parts)
}
