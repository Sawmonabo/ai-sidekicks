//! What a Claude Code tool call does, read from its tool and input when it starts: a web search's
//! query, else what the call's ask would name (a file search's pattern among them), else the open
//! kind over its name.

use crate::tools::CLAUDE_BUILT_IN_TOOLS;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::ToolActivityPayload;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::tool_call_action::{
    compose_ask_tool_call_action, compose_tool_call_action,
};
use sidekicks_provider::tool_call_action::{tool_argument_summary, tool_word};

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
    offset: Option<Value>,
}

/// What the call to `tool_name` with `input`, as Claude Code sent it, does; an input that does not
/// read as an object reads as an empty one.
fn read_claude_tool_call_action(
    tool_name: &FreeFormText<EVENT_FIELD_MAX_LEN>,
    input: Option<&RawValue>,
) -> ToolCallAction {
    let input = input
        .and_then(|input| serde_json::from_str::<ClaudeActionInput>(input.get()).ok())
        .unwrap_or_default();
    let line = input
        .offset
        .as_ref()
        .and_then(Value::as_u64)
        .and_then(SafeInt::new);
    let input = input.into_members();
    if let Some(action) = read_search_member(tool_name.as_str())
        .and_then(|member| read_non_empty_string(&input, member))
        .and_then(|subject| compose_tool_call_action(ToolCallActionKind::Search, subject))
    {
        return action;
    }
    if let Some(action) = match tool_name.as_str() {
        "PowerShell" => read_non_empty_string(&input, "command")
            .and_then(|text| compose_tool_call_action(ToolCallActionKind::Command, text)),
        "MultiEdit" => read_non_empty_string(&input, "file_path")
            .and_then(|text| compose_tool_call_action(ToolCallActionKind::FileChange, text)),
        _ => None,
    } {
        return action;
    }
    let mut action =
        compose_ask_tool_call_action(&read_action(tool_name.as_str(), &input), tool_name);
    if action.kind == ToolCallActionKind::FileRead {
        action.line = line;
    }
    action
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

// The input member a web search names its query in; a file search reads as its ask would name it.
fn read_search_member(tool_name: &str) -> Option<&'static str> {
    (tool_name == "WebSearch").then_some("query")
}

type EventText = FreeFormText<EVENT_FIELD_MAX_LEN>;

/// The call's display name and arguments stay with it until the result. The hook supplies the
/// server after the assistant frame, identified by the same tool use id.
#[derive(Clone)]
pub(super) struct ClaudeToolHeading {
    pub(super) word: Option<EventText>,
    pub(super) server: Option<EventText>,
    parts: Option<BoundedVec<EventText, 1, EVENT_FIELD_MAX_LEN>>,
}

impl ClaudeToolHeading {
    /// Resolve a built-in or the delivered name of a call restored from the log.
    pub(super) fn from_name(name: &str) -> Self {
        let word = CLAUDE_BUILT_IN_TOOLS
            .into_iter()
            .find_map(|(tool, word)| (tool == name).then_some(word))
            .unwrap_or(name);
        Self {
            word: tool_word(word),
            server: None,
            parts: None,
        }
    }

    /// Take the tool's own name when the assistant reported one. Only generic tools need their
    /// input read as parts, so a large file write's content never enters a heading.
    pub(super) fn read(
        &mut self,
        name: &EventText,
        own_name: Option<&str>,
        input: Option<&RawValue>,
    ) -> ToolCallAction {
        if let Some(word) = own_name.and_then(tool_word) {
            self.word = Some(word);
        }
        let action = read_claude_tool_call_action(name, input);
        if action.kind == ToolCallActionKind::Tool {
            self.parts = input
                .and_then(|input| serde_json::from_str::<Value>(input.get()).ok())
                .as_ref()
                .and_then(tool_argument_summary);
        }
        action
    }

    /// The call's heading on an opening or its result. The opening carries the action.
    pub(super) fn activity(
        &self,
        session_id: SessionId,
        run_id: RunId,
        tool_name: EventText,
        tool_call_id: ToolCallId,
        duration_ms: Option<SafeInt<0>>,
        action: Option<ToolCallAction>,
    ) -> ToolActivityPayload {
        ToolActivityPayload {
            session_id,
            run_id,
            tool_name,
            tool_word: self.word.clone(),
            mcp_server_label: self.server.clone(),
            tool_argument_summary: self.parts.clone(),
            tool_call_id: Some(tool_call_id),
            duration_ms,
            omitted_patches: None,
            patch_output: None,
            action,
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        }
    }
}
