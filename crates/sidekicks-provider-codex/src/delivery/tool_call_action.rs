//! What a Codex tool item does, read from the item: a command's line as Codex unwraps it from its
//! shell where its parse leaves the line whole, else past its shell's `-lc` wrapper, a change's
//! first file, a viewed image's path, a web search's query or the host of the page it opens, a
//! tool server's tool, else the open kind over the tool's name. Codex starts a web search with no
//! query and names it only when the item completes, so that start records a search with no
//! subject and the completed item records the act whole.

use std::borrow::Cow;
use std::path::PathBuf;

use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_policy::shell_commands::unwrap_shell_command_line;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::record_readers::{read_non_empty_string, read_url_host};
use sidekicks_provider::tool_call_action::{
    compose_open_tool_call_action, compose_tool_call_action,
};

use crate::app_server_protocol::{
    COMMAND_EXECUTION_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE, IMAGE_VIEW_ITEM_TYPE,
    MCP_TOOL_CALL_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::rows::item_type;

/// The web search action that opens a page, whose `url` names the host it reaches.
const CODEX_OPEN_PAGE_ACTION_TYPE: &str = "openPage";

/// The command action Codex gives a line it does not parse into reads, listings and searches,
/// naming the whole line past its shell.
const CODEX_UNKNOWN_COMMAND_ACTION_TYPE: &str = "unknown";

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

// What the item's own members say it does: a web search is a search before Codex names its
// query; `None` for an item no kind covers or one that names no subject.
fn read_codex_item_action(
    item: &Map<String, Value>,
    line_shells: &[PathBuf],
) -> Option<ToolCallAction> {
    let read = |member: &str| read_non_empty_string(item, member);
    match item_type(item) {
        Some(COMMAND_EXECUTION_ITEM_TYPE) => read("command").and_then(|command| {
            let shown = read_codex_parsed_command(item).map_or_else(
                || unwrap_shell_command_line(command, line_shells),
                Cow::Borrowed,
            );
            compose_tool_call_action(ToolCallActionKind::Command, &shown)
        }),
        // The first change naming a path, read alone, so no patch is read again to name it.
        Some(FILE_CHANGE_ITEM_TYPE) => item
            .get("changes")
            .and_then(Value::as_array)
            .and_then(|changes| {
                changes
                    .iter()
                    .find_map(|change| read_non_empty_string(change.as_object()?, "path"))
            })
            .and_then(|path| compose_tool_call_action(ToolCallActionKind::FileChange, path)),
        Some(IMAGE_VIEW_ITEM_TYPE) => read("path")
            .and_then(|path| compose_tool_call_action(ToolCallActionKind::FileRead, path)),
        Some(WEB_SEARCH_ITEM_TYPE) => Some(read_codex_web_search_action(item)),
        Some(MCP_TOOL_CALL_ITEM_TYPE) => {
            read("server").zip(read("tool")).and_then(|(server, tool)| {
                compose_tool_call_action(
                    ToolCallActionKind::Tool,
                    &compose_tool_server_tool_name(server, tool),
                )
            })
        }
        Some(_) | None => None,
    }
}

/// The whole line of a command item or ask, `members`, as Codex unwraps it from its shell: its
/// `commandActions` where they are one `unknown` action, which Codex gives for any line it does not
/// read whole as reads, listings and searches; `None` otherwise, since a read, listing or search
/// names only its primary command, a `cd` or a formatting step before or after it left out.
pub(super) fn read_codex_parsed_command(members: &Map<String, Value>) -> Option<&str> {
    match members.get("commandActions")?.as_array()?.as_slice() {
        [action] => {
            let action = action.as_object()?;
            (action.get("type")?.as_str()? == CODEX_UNKNOWN_COMMAND_ACTION_TYPE)
                .then(|| read_non_empty_string(action, "command"))
                .flatten()
        }
        _ => None,
    }
}

// A web search item's act: a page it opens reaches that page's host; any other is a search for
// the `query` Codex words its action as, with no subject while that is empty.
fn read_codex_web_search_action(item: &Map<String, Value>) -> ToolCallAction {
    let action = item.get("action").and_then(Value::as_object);
    if let Some(action) = action
        && read_non_empty_string(action, "type") == Some(CODEX_OPEN_PAGE_ACTION_TYPE)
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
        })
}
