//! What a Claude Code tool call does, read from its tool and input when it starts: a search's
//! pattern or query, else what the call's ask would name, else the open kind over its name.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::tool_call_action::{
    compose_ask_tool_call_action, compose_tool_call_action,
};

use crate::delivery::ask_action::read_action;

// The members of a call's input an action is read from; any other is skipped unread, so a large
// write's content is never copied.
#[derive(Default, Deserialize)]
struct ClaudeActionInput {
    command: Option<Value>,
    file_path: Option<Value>,
    notebook_path: Option<Value>,
    path: Option<Value>,
    url: Option<Value>,
    pattern: Option<Value>,
    query: Option<Value>,
}

/// What the call to `tool_name` with `input`, as Claude Code sent it, does; an input that does not
/// read as an object reads as an empty one.
pub(super) fn read_claude_tool_call_action(
    tool_name: &FreeFormText<EVENT_FIELD_MAX_LEN>,
    input: Option<&RawValue>,
) -> ToolCallAction {
    let input = input
        .and_then(|input| serde_json::from_str::<ClaudeActionInput>(input.get()).ok())
        .unwrap_or_default()
        .into_members();
    if let Some(action) = read_search_member(tool_name.as_str())
        .and_then(|member| read_non_empty_string(&input, member))
        .and_then(|subject| compose_tool_call_action(ToolCallActionKind::Search, subject))
    {
        return action;
    }
    compose_ask_tool_call_action(&read_action(tool_name.as_str(), &input), tool_name)
}

impl ClaudeActionInput {
    // The members read, by their names in the input.
    fn into_members(self) -> Map<String, Value> {
        [
            ("command", self.command),
            ("file_path", self.file_path),
            ("notebook_path", self.notebook_path),
            ("path", self.path),
            ("url", self.url),
            ("pattern", self.pattern),
            ("query", self.query),
        ]
        .into_iter()
        .filter_map(|(member, value)| Some((member.to_owned(), value?)))
        .collect()
    }
}

// The input member a search names its pattern or its query in.
fn read_search_member(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "Grep" | "Glob" => Some("pattern"),
        "WebSearch" => Some("query"),
        _ => None,
    }
}
