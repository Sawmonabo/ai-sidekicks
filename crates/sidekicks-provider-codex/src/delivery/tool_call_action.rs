//! What a Codex tool item does, read from the item: a command's whole line past its shell's `-lc`
//! wrapper, as Codex's own screen shows it, a change's first file, a viewed image's path, a web
//! search's query or the host of the page it opens, a tool server's tool, else the open kind over
//! the tool's name. Codex starts a web search with no query and names it only when the item
//! completes, so that start records a search with no subject and the completed item records the
//! act whole.

use std::path::PathBuf;

use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_policy::shell_commands::unwrap_shell_command_line;
use sidekicks_provider::record_readers::{read_non_empty_string, read_url_host};
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_provider::tool_call_action::{
    compose_open_tool_call_action, compose_tool_call_action,
};

use crate::app_server_protocol::{
    COMMAND_EXECUTION_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE, IMAGE_GENERATION_ITEM_TYPE,
    IMAGE_VIEW_ITEM_TYPE, MCP_TOOL_CALL_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::patches::{CodexFileMove, CodexPatchChangeKind, read_change_kind};
use crate::delivery::rows::item_type;
use crate::tools::{
    CODEX_BUILT_IN_TOOLS, CODEX_COMMAND_TOOL, CODEX_PATCH_TOOL, CODEX_WEB_SEARCH_TOOL,
};

/// The web search action that opens a page, whose `url` names the host it reaches.
const CODEX_OPEN_PAGE_ACTION_TYPE: &str = "openPage";

/// What the tool item `item`, named `tool_name` on its row, does as its start records it; a
/// command's line is read without the `-lc` wrapper of any of `line_shells`, the shells Codex
/// starts a line with, or of a system shell.
pub(super) fn read_codex_tool_call_action(
    item: &Map<String, Value>,
    tool_name: &FreeFormText<EVENT_FIELD_MAX_LEN>,
    line_shells: &[PathBuf],
) -> ToolCallAction {
    read_codex_item_action(item, line_shells)
        .unwrap_or_else(|| compose_open_tool_call_action(tool_name))
}

/// What the completed tool item `item` does, for a call whose start's act named no subject: its
/// act once it names one, read as [`read_codex_tool_call_action`] reads a start; `None` while it
/// still names none.
pub(super) fn read_codex_named_tool_call_action(
    item: &Map<String, Value>,
    line_shells: &[PathBuf],
) -> Option<ToolCallAction> {
    read_codex_item_action(item, line_shells).filter(|action| action.subject.is_some())
}

// A search or file edit can start before the item names its query or path.
fn read_codex_item_action(
    item: &Map<String, Value>,
    line_shells: &[PathBuf],
) -> Option<ToolCallAction> {
    let read = |member: &str| read_non_empty_string(item, member);
    match item_type(item) {
        Some(COMMAND_EXECUTION_ITEM_TYPE) => {
            if let Some((operation, first)) = command_operation(item) {
                let target = match operation {
                    "read" => read_non_empty_string(first, "path").and_then(|path| {
                        compose_tool_call_action(ToolCallActionKind::FileRead, path)
                    }),
                    "search" => read_non_empty_string(first, "query").and_then(|query| {
                        compose_tool_call_action(ToolCallActionKind::Search, query)
                    }),
                    _ => None,
                };
                if target.is_some() {
                    return target;
                }
            }
            read("command").and_then(|command| {
                compose_tool_call_action(
                    ToolCallActionKind::Command,
                    &unwrap_shell_command_line(command, line_shells),
                )
            })
        }
        Some(FILE_CHANGE_ITEM_TYPE) => Some(read_file_action(item)),
        Some(IMAGE_VIEW_ITEM_TYPE) => read("path")
            .and_then(|path| compose_tool_call_action(ToolCallActionKind::FileRead, path)),
        Some(WEB_SEARCH_ITEM_TYPE) => Some(read_codex_web_search_action(item)),
        Some(MCP_TOOL_CALL_ITEM_TYPE) => {
            read("tool").and_then(|name| compose_tool_call_action(ToolCallActionKind::Tool, name))
        }
        Some(_) | None => None,
    }
}

// The first changed file by its new name, or an edit waiting for its first path.
fn read_file_action(item: &Map<String, Value>) -> ToolCallAction {
    let kind = ToolCallActionKind::FileChange;
    item.get("changes")
        .and_then(Value::as_array)
        .and_then(|changes| {
            changes.iter().find_map(|change| {
                let change = change.as_object()?;
                match read_change_kind(change) {
                    Some(CodexPatchChangeKind::Update(CodexFileMove::To(path))) => {
                        compose_tool_call_action(kind, path.as_str())
                    }
                    _ => compose_tool_call_action(kind, read_non_empty_string(change, "path")?),
                }
            })
        })
        .unwrap_or(ToolCallAction {
            kind,
            subject: None,
            line: None,
            column: None,
        })
}

// A web search item's act: a page it opens reaches that page's host; any other is a search for
// the `query` Codex words its action as, with no subject while that is empty.
fn read_codex_web_search_action(item: &Map<String, Value>) -> ToolCallAction {
    let action = item.get("action").and_then(Value::as_object);
    if let Some(action) = action
        && read_non_empty_string(action, "type")
            .is_some_and(|kind| matches!(kind, CODEX_OPEN_PAGE_ACTION_TYPE | "findInPage"))
        && let Some(network) = read_url_host(action.get("url"))
            .and_then(|host| compose_tool_call_action(ToolCallActionKind::Network, &host))
    {
        return network;
    }
    read_non_empty_string(item, "query")
        .and_then(|query| compose_tool_call_action(ToolCallActionKind::Search, query))
        .unwrap_or(ToolCallAction {
            kind: ToolCallActionKind::Search,
            subject: None,
            line: None,
            column: None,
        })
}

// A mixed command remains one command. Only the provider can identify the operations in it.
fn command_operation(item: &Map<String, Value>) -> Option<(&str, &Map<String, Value>)> {
    let actions = item.get("commandActions")?.as_array()?;
    let first = actions.first()?.as_object()?;
    let kind = read_non_empty_string(first, "type")?;
    actions
        .iter()
        .all(|action| action.get("type").and_then(Value::as_str) == Some(kind))
        .then_some((kind, first))
}

fn patch_word(item: &Map<String, Value>) -> Option<&'static str> {
    let changes = item.get("changes")?.as_array()?;
    let mut kinds = changes
        .iter()
        .map(|change| match read_change_kind(change.as_object()?)? {
            CodexPatchChangeKind::Add => Some("Write"),
            CodexPatchChangeKind::Delete => Some("Delete"),
            CodexPatchChangeKind::Update(_) => None,
        });
    let first = kinds.next()??;
    kinds.all(|kind| kind == Some(first)).then_some(first)
}

/// Use the same words as the picker, specializing only where the item reports more detail.
pub(super) fn codex_tool_word(
    item: &Map<String, Value>,
    name: &str,
) -> Option<FreeFormText<EVENT_FIELD_MAX_LEN>> {
    let builtin = |name| {
        CODEX_BUILT_IN_TOOLS
            .into_iter()
            .find_map(|(tool, word)| (name == tool).then_some(word))
    };
    let word = match item_type(item) {
        Some(COMMAND_EXECUTION_ITEM_TYPE) => match command_operation(item) {
            Some(("read", _)) => Some("Read"),
            Some(("listFiles", _)) => Some("ListFiles"),
            Some(("search", _)) => Some("Search"),
            _ => builtin(CODEX_COMMAND_TOOL),
        },
        Some(FILE_CHANGE_ITEM_TYPE) => patch_word(item).or_else(|| builtin(CODEX_PATCH_TOOL)),
        Some(WEB_SEARCH_ITEM_TYPE) => match item
            .get("action")
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str)
        {
            Some(CODEX_OPEN_PAGE_ACTION_TYPE | "findInPage") => Some("WebFetch"),
            _ => builtin(CODEX_WEB_SEARCH_TOOL),
        },
        Some(IMAGE_VIEW_ITEM_TYPE) => Some("ViewImage"),
        Some(IMAGE_GENERATION_ITEM_TYPE) => Some("GenerateImage"),
        Some(MCP_TOOL_CALL_ITEM_TYPE) => read_non_empty_string(item, "tool"),
        _ => None,
    };
    tool_word(word.unwrap_or(name))
}
