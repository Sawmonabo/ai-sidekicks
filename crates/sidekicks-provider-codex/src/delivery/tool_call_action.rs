//! A Codex tool's word and action, read together from the provider's item. A search can start
//! before Codex names the query or reports that it opened a page.

use std::path::PathBuf;

use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind};
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::{scrub_credentials, strip_url_queries};
use sidekicks_policy::shell_commands::unwrap_shell_command_line;
use sidekicks_provider::driver::mcp_server::address::read_server_address;
use sidekicks_provider::record_readers::{read_non_empty_string, read_url_host};
use sidekicks_provider::tool_call_action::{argument_part, compose_tool_call_action, tool_word};

use crate::app_server_protocol::{
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, COMMAND_EXECUTION_ITEM_TYPE, DYNAMIC_TOOL_CALL_ITEM_TYPE,
    FILE_CHANGE_ITEM_TYPE, IMAGE_GENERATION_ITEM_TYPE, IMAGE_VIEW_ITEM_TYPE,
    MCP_TOOL_CALL_ITEM_TYPE, SLEEP_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::patches::{CodexFileMove, CodexPatchChangeKind, read_change_kind};
use crate::delivery::rows::{OpeningAction, item_type};
use crate::tools::{
    CODEX_BUILT_IN_TOOLS, CODEX_COMMAND_TOOL, CODEX_PATCH_TOOL, CODEX_WEB_SEARCH_TOOL,
};

/// What an item can add to the heading at this point in the call.
#[derive(Clone, Copy)]
pub(super) enum ToolRowPhase {
    /// Record all available facts.
    Opening,
    /// A completion can arrive alone or after an invocation imported on resume.
    Ending(Option<OpeningAction>),
}

/// The display word and typed action. Only an item's own tool name can supply an unmapped word.
pub(super) fn read_codex_tool_call_action(
    item: &Map<String, Value>,
    name: Option<&str>,
    line_shells: &[PathBuf],
    phase: ToolRowPhase,
) -> (
    Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    Option<ToolCallAction>,
) {
    let opening = matches!(phase, ToolRowPhase::Opening);
    let (word, action) = match item_type(item) {
        Some(COMMAND_EXECUTION_ITEM_TYPE) => read_command(item, line_shells, phase),
        Some(FILE_CHANGE_ITEM_TYPE) => read_file_change(item, opening),
        Some(IMAGE_VIEW_ITEM_TYPE) => (
            Some("ViewImage"),
            named_action(
                ToolCallActionKind::FileRead,
                read_non_empty_string(item, "path"),
            ),
        ),
        Some(WEB_SEARCH_ITEM_TYPE) => read_web_search(item, phase),
        Some(IMAGE_GENERATION_ITEM_TYPE) => (
            Some("GenerateImage"),
            named_action(ToolCallActionKind::Tool, name),
        ),
        Some(
            MCP_TOOL_CALL_ITEM_TYPE
            | DYNAMIC_TOOL_CALL_ITEM_TYPE
            | COLLAB_AGENT_TOOL_CALL_ITEM_TYPE
            | SLEEP_ITEM_TYPE,
        ) => (name, named_action(ToolCallActionKind::Tool, name)),
        _ => return (None, None),
    };
    let adds_action = match phase {
        ToolRowPhase::Opening => true,
        ToolRowPhase::Ending(None) => {
            item_type(item) == Some(WEB_SEARCH_ITEM_TYPE)
                && (action.subject.is_some() || action.kind == ToolCallActionKind::Network)
        }
        ToolRowPhase::Ending(Some(previous)) => {
            if previous.kind == ToolCallActionKind::Network
                && action.kind == ToolCallActionKind::Search
            {
                return (None, None);
            }
            // A page lookup can refine a search with just a find pattern. Keep a known
            // subject if the result doesn't name a host.
            if previous.kind == ToolCallActionKind::Search
                && action.kind == ToolCallActionKind::Network
            {
                !previous.has_subject || action.subject.is_some()
            } else {
                !previous.has_subject && action.subject.is_some()
            }
        }
    };
    (word.and_then(tool_word), adds_action.then_some(action))
}

/// Inputs Codex can first disclose with the result. The action already carries a single query
/// or host. Keep a batch in order, the page and pattern, or the paths of the input images.
pub(super) fn read_codex_action_arguments(
    item: &Map<String, Value>,
) -> Option<BoundedVec<FreeFormText<EVENT_FIELD_MAX_LEN>, 1, EVENT_FIELD_MAX_LEN>> {
    let parts = match item_type(item)? {
        WEB_SEARCH_ITEM_TYPE => {
            let action = item.get("action")?.as_object()?;
            match read_non_empty_string(action, "type")? {
                "search" => action
                    .get("queries")?
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|query| argument_part(&scrub_input(query)))
                    .take(EVENT_FIELD_MAX_LEN)
                    .collect(),
                "openPage" | "findInPage" => {
                    let page = read_non_empty_string(action, "url").and_then(|url| {
                        let address = read_server_address(&strip_url_queries(url));
                        address.identity?;
                        argument_part(&address.stripped_url)
                    });
                    let pattern = read_non_empty_string(action, "pattern")
                        .and_then(|pattern| argument_part(&scrub_input(pattern)));
                    [page, pattern].into_iter().flatten().collect()
                }
                _ => return None,
            }
        }
        IMAGE_GENERATION_ITEM_TYPE => item
            .get("inputImages")?
            .as_array()?
            .iter()
            .filter_map(|image| image.get("path")?.as_str())
            .filter_map(|path| argument_part(&scrub_input(path)))
            .take(EVENT_FIELD_MAX_LEN)
            .collect(),
        _ => return None,
    };
    BoundedVec::new(parts)
}

fn scrub_input(text: &str) -> String {
    strip_url_queries(&scrub_credentials(text))
}

fn builtin_word(name: &str) -> &'static str {
    CODEX_BUILT_IN_TOOLS
        .into_iter()
        .find_map(|(tool, word)| (name == tool).then_some(word))
        .expect("the command, patch and search tools are built-ins")
}

fn named_action(kind: ToolCallActionKind, subject: Option<&str>) -> ToolCallAction {
    subject
        .and_then(|text| compose_tool_call_action(kind, text))
        .unwrap_or(ToolCallAction {
            kind,
            subject: None,
            line: None,
            column: None,
            notebook_cell_id: None,
            app_tool_family: None,
            mcp_server_pending: None,
        })
}

// A single operation can name a path or query. A chain needs the whole command, even when all
// its operations have the same kind. An end without parsed actions keeps the opening's word.
fn read_command(
    item: &Map<String, Value>,
    line_shells: &[PathBuf],
    phase: ToolRowPhase,
) -> (Option<&'static str>, ToolCallAction) {
    let actions = item
        .get("commandActions")
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice);
    let kind = actions
        .first()
        .and_then(|action| action.get("type")?.as_str())
        .filter(|kind| {
            actions
                .iter()
                .all(|action| action.get("type").and_then(Value::as_str) == Some(*kind))
        });
    let (word, target) = match kind {
        Some("read") => (Some("Read"), Some((ToolCallActionKind::FileRead, "path"))),
        Some("listFiles") => (
            Some("ListFiles"),
            Some((ToolCallActionKind::FileRead, "path")),
        ),
        Some("search") => (Some("Search"), Some((ToolCallActionKind::Search, "query"))),
        _ => (
            (matches!(phase, ToolRowPhase::Opening) || !actions.is_empty())
                .then(|| builtin_word(CODEX_COMMAND_TOOL)),
            None,
        ),
    };
    if let ([action], Some((kind, key))) = (actions, target)
        && let Some(subject) = action.get(key).and_then(Value::as_str)
        && let Some(action) = compose_tool_call_action(kind, subject)
    {
        return (word, action);
    }
    // The command's end repeats the line. Only unwrap it when the row needs a subject.
    let line = match phase {
        ToolRowPhase::Opening
        | ToolRowPhase::Ending(Some(OpeningAction {
            has_subject: false, ..
        })) => read_non_empty_string(item, "command")
            .map(|command| unwrap_shell_command_line(command, line_shells)),
        ToolRowPhase::Ending(_) => None,
    };
    (
        word,
        named_action(ToolCallActionKind::Command, line.as_deref()),
    )
}

// The first changed file by its new name, or an edit waiting for its first path.
fn read_file_change(
    item: &Map<String, Value>,
    opening: bool,
) -> (Option<&'static str>, ToolCallAction) {
    let kind = ToolCallActionKind::FileChange;
    let changes = item
        .get("changes")
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice);
    let word = (opening || !changes.is_empty()).then(|| patch_word(changes));
    let first = changes.iter().find_map(|change| {
        let change = change.as_object()?;
        match read_change_kind(change) {
            Some(CodexPatchChangeKind::Update(CodexFileMove::To(path))) => {
                compose_tool_call_action(kind, path.as_str())
            }
            _ => compose_tool_call_action(kind, read_non_empty_string(change, "path")?),
        }
    });
    (word, first.unwrap_or_else(|| named_action(kind, None)))
}

fn read_web_search(
    item: &Map<String, Value>,
    phase: ToolRowPhase,
) -> (Option<&'static str>, ToolCallAction) {
    let action = item.get("action").and_then(Value::as_object);
    let kind = action.and_then(|action| read_non_empty_string(action, "type"));
    if matches!(kind, Some("openPage" | "findInPage")) {
        let host = read_url_host(action.and_then(|action| action.get("url")));
        return (
            Some("WebFetch"),
            named_action(ToolCallActionKind::Network, host.as_deref()),
        );
    }
    let query = read_non_empty_string(item, "query")
        .or_else(|| read_non_empty_string(action?, "query"))
        .map(scrub_input);
    let word = (matches!(phase, ToolRowPhase::Opening)
        || kind == Some("search")
        || (matches!(phase, ToolRowPhase::Ending(None)) && query.is_some()))
    .then(|| builtin_word(CODEX_WEB_SEARCH_TOOL));
    (
        word,
        named_action(ToolCallActionKind::Search, query.as_deref()),
    )
}

fn patch_word(changes: &[Value]) -> &'static str {
    let mut kinds = changes
        .iter()
        .map(|change| match read_change_kind(change.as_object()?)? {
            CodexPatchChangeKind::Add => Some("Write"),
            CodexPatchChangeKind::Delete => Some("Delete"),
            CodexPatchChangeKind::Update(_) => None,
        });
    if let Some(Some(first)) = kinds.next()
        && kinds.all(|kind| kind == Some(first))
    {
        return first;
    }
    builtin_word(CODEX_PATCH_TOOL)
}
