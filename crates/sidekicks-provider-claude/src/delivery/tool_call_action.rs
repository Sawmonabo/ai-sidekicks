//! What a Claude Code tool call does, read from its tool and input when it starts: a web search's
//! query, else what the call's ask would name (a file search's pattern among them), else the open
//! kind over its name.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::event::declared_variants::{
    AdvisorCall, ToolActivityPayload, ToolCallBackgroundedPayload,
};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind, ToolCallId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::port::held_tool_calls::HeldToolHeading;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::tool_call_action::{
    argument_part, compose_ask_tool_call_action, compose_tool_call_action, daemon_tool_family,
    tool_argument_summary, tool_word,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAMES;
use sidekicks_store::transcript::whole_patch::WholePatchFile;

use crate::delivery::ask_action::read_action;
use crate::delivery::file_tool_writes::ClaudeFileTool;
use crate::delivery::patches::read_claude_patch_file;
use crate::delivery::turn_readings::ClaudeTaskTool;
use crate::tools::CLAUDE_BUILT_IN_TOOLS;

type EventText = FreeFormText<EVENT_FIELD_MAX_LEN>;
type ArgumentSummary = BoundedVec<EventText, 1, EVENT_FIELD_MAX_LEN>;

/// The display facts that follow an opening into its result, even after a background handoff.
#[derive(Clone, Default)]
pub(super) struct ClaudeToolHeading {
    /// The task operation identified at the native opening.
    pub(super) task_tool: Option<ClaudeTaskTool>,
    /// The native advisor's identity and its result, if one has arrived.
    pub(super) advisor: Option<AdvisorCall>,
    facts: HeldToolHeading,
    mcp_name: McpName,
    late_parts: bool,
}

/// A daemon request identifies the tool that actually ran, even if the frame disagrees.
#[derive(Clone, Default)]
enum McpName {
    #[default]
    Missing,
    Metadata(McpToolName),
    Restored,
    Daemon,
}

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
    if tool_name.as_str() == "MultiEdit"
        && let Some(action) = read_non_empty_string(&input, "file_path")
            .and_then(|text| compose_tool_call_action(ToolCallActionKind::FileChange, text))
    {
        return action;
    }
    let (reading, _) = read_action(tool_name.as_str(), &input);
    let mut action = compose_ask_tool_call_action(&reading, tool_name);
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

impl ClaudeToolHeading {
    /// A restored MCP identifier alone cannot replace the original opening's word.
    pub(super) fn from_name(name: &str) -> Self {
        if name.starts_with(TOOL_SERVER_TOOL_PREFIX) {
            return Self::default();
        }
        let word = CLAUDE_BUILT_IN_TOOLS
            .into_iter()
            .find_map(|(tool, word)| (tool == name).then_some(word))
            .unwrap_or(name);
        Self {
            facts: HeldToolHeading {
                word: tool_word(word),
                ..HeldToolHeading::default()
            },
            ..Self::default()
        }
    }

    /// Recovered display facts carry no authority to select a tool.
    pub(super) fn restored(facts: &HeldToolHeading) -> Self {
        Self {
            facts: facts.clone(),
            mcp_name: if facts.word.is_some() {
                McpName::Restored
            } else {
                McpName::Missing
            },
            ..Self::default()
        }
    }

    /// The handoff only needs changes since invocation. The server is reported by a later hook.
    pub(super) fn backgrounded(
        &self,
        session_id: SessionId,
        run_id: RunId,
        tool_name: EventText,
        tool_call_id: ToolCallId,
        task_id: EventText,
        survives_restart: bool,
    ) -> ToolCallBackgroundedPayload {
        ToolCallBackgroundedPayload {
            session_id,
            run_id,
            tool_name,
            tool_call_id,
            task_id,
            survives_restart,
            tool_word: self
                .facts
                .late_action
                .as_ref()
                .and(self.facts.word.as_ref())
                .cloned(),
            mcp_server_label: self.facts.server.clone(),
            tool_argument_summary: self.late_parts.then(|| self.facts.parts.clone()),
            action: self.facts.late_action.clone(),
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        }
    }

    /// Read the typed subject or the tool's own arguments. MCP inputs never select a built-in.
    pub(super) fn read(
        &mut self,
        name: &EventText,
        own_name: Option<&McpToolName>,
        input: Option<&RawValue>,
        mcp: bool,
    ) -> ToolCallAction {
        if mcp {
            self.enrich_mcp(own_name, input);
            self.late_parts = false;
            let mut action = self.facts.late_action.take().unwrap_or(ToolCallAction {
                kind: ToolCallActionKind::Tool,
                subject: None,
                line: None,
                column: None,
                notebook_cell_id: None,
                app_tool_family: None,
                mcp_server_pending: None,
            });
            // Claude can emit the MCP block before the hook names its server.
            if self.facts.server.is_none() && !matches!(self.mcp_name, McpName::Daemon) {
                action.mcp_server_pending = Some(True::default());
            }
            return action;
        }
        let action = read_claude_tool_call_action(name, input);
        if action.kind == ToolCallActionKind::Tool {
            self.facts.parts = read_arguments(input);
        }
        action
    }

    /// An insert's input names its neighbor. Only a successful result identifies the edited cell.
    pub(super) fn read_patch(
        &mut self,
        tool: ClaudeFileTool,
        (raw, result): &(&RawValue, Value),
    ) -> Option<WholePatchFile> {
        let patch = read_claude_patch_file(tool, result, raw)?;
        if tool == ClaudeFileTool::NotebookEdit
            && let Some(result) = result.as_object()
            && let Some(cell) = read_non_empty_string(result, "cell_id")
            && let Ok(cell) = EventText::new(cell.to_owned())
            && let Some(path) = tool.result_path(result)
            && let Some(mut action) = compose_tool_call_action(ToolCallActionKind::FileChange, path)
        {
            action.notebook_cell_id = Some(cell);
            self.facts.late_action = Some(action);
        }
        Some(patch)
    }

    /// Keep the configured server separate from both the raw identifier and the tool's name.
    pub(super) fn name_server(&mut self, name: &str) {
        if !matches!(self.mcp_name, McpName::Daemon | McpName::Restored)
            && self.facts.server.is_none()
            && let Ok(server) = McpServerName::new(name.to_owned())
        {
            self.facts.server = argument_part(server.as_str());
        }
    }

    /// A verified saved name can fill gaps, including a server missing from a restored heading.
    pub(super) fn saved_name(&mut self, server: &McpServerName, tool: &McpToolName) {
        if self
            .facts
            .server
            .as_ref()
            .is_some_and(|known| known.as_str() != server.as_str())
        {
            return;
        }
        self.enrich_mcp(Some(tool), None);
        let agrees = match &self.mcp_name {
            McpName::Metadata(known) => known == tool,
            McpName::Restored => self.facts.word == tool_word(tool.as_str()),
            McpName::Missing | McpName::Daemon => false,
        };
        if agrees
            && self.facts.server.is_none()
            && !DAEMON_TOOL_SERVER_NAMES.contains(&server.as_str())
        {
            self.facts.server = argument_part(server.as_str());
        }
    }

    /// A repeated assistant frame may fill missing facts about the same tool.
    pub(super) fn enrich_mcp(&mut self, name: Option<&McpToolName>, input: Option<&RawValue>) {
        match &self.mcp_name {
            McpName::Daemon | McpName::Restored => return,
            McpName::Metadata(known) if name.is_some_and(|name| name != known) => return,
            McpName::Missing => {
                if let Some(name) = name
                    && let Some(word) = tool_word(name.as_str())
                {
                    self.mcp_name = McpName::Metadata(name.clone());
                    self.set_mcp_word(name, word);
                }
            }
            McpName::Metadata(_) => {}
        }
        if self.facts.parts.is_none() {
            self.facts.parts = read_arguments(input);
            self.late_parts = self.facts.parts.is_some();
        }
    }

    /// Keep the actual request's name and arguments together on a conflicting frame.
    pub(super) fn name_daemon_call(&mut self, name: &McpToolName, input: Option<&RawValue>) {
        if matches!(self.mcp_name, McpName::Daemon) {
            return;
        }
        let Some(word) = tool_word(name.as_str()) else {
            return;
        };
        let family = daemon_tool_family(name.as_str());
        if family.is_some() || !matches!(&self.mcp_name, McpName::Metadata(known) if known == name)
        {
            self.set_mcp_word(name, word);
            if let Some(action) = &mut self.facts.late_action {
                action.app_tool_family = family;
            }
        }
        let corrected = matches!(&self.mcp_name, McpName::Metadata(known) if known != name);
        if input.is_some() || corrected {
            let parts = read_arguments(input);
            self.late_parts |= corrected || self.facts.parts != parts;
            self.facts.parts = parts;
        }
        self.facts.server = None;
        self.mcp_name = McpName::Daemon;
    }

    fn set_mcp_word(&mut self, name: &McpToolName, word: EventText) {
        self.facts.word = Some(word);
        self.facts.late_action = compose_tool_call_action(ToolCallActionKind::Tool, name.as_str());
    }

    /// Only a newly named action needs to travel on a result.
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
            tool_word: self.facts.word.clone(),
            task_list: self.task_tool.map(|_| True::default()),
            advisor: self.advisor.clone(),
            mcp_server_label: self.facts.server.clone(),
            tool_argument_summary: self.facts.parts.clone(),
            tool_call_id: Some(tool_call_id),
            task_id: None,
            duration_ms,
            omitted_patches: None,
            patch_output: None,
            action: action.or_else(|| self.facts.late_action.clone()),
            source_epoch: None,
            source_position: None,
            content_length: None,
            content_encoding: None,
        }
    }
}

fn read_arguments(input: Option<&RawValue>) -> Option<ArgumentSummary> {
    let input = serde_json::from_str::<Value>(input?.get()).ok()?;
    tool_argument_summary(&input)
}
