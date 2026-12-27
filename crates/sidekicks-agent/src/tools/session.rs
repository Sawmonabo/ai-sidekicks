//! The contracts of the twelve session tools, through which a session reaches the person's other
//! sessions: the rules every session holds, the errors every tool shares, and each tool's
//! description, arguments and result, all twelve here, one file each.

use schemars::Schema;
use serde_json::{Value, json};
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
pub use sidekicks_contracts::session::peer::read::{
    PAGE_CURSOR_MAX_LEN, PageCursor, SESSION_ITEM_ID_MAX_LEN, SessionReference,
};
pub(crate) use sidekicks_contracts::session::peer::read::{text_field, text_limits};

use crate::tools::group::AgentTool;

pub mod ask;
pub mod errors;
pub mod group;
pub mod list;
pub mod options;
pub mod read;
pub mod remind;
pub mod rules;
pub mod search;
pub mod send;
pub mod start;
pub mod stop;
pub mod update;
pub mod wait;

/// The twelve session tools, each with the gate its module declares and its arguments' type; the
/// one list of them.
pub const TOOLS: [AgentTool; 12] = [
    AgentTool::of::<list::SessionListArguments>(list::DESCRIPTION, list::GATE),
    AgentTool::of::<search::SessionSearchArguments>(search::DESCRIPTION, search::GATE),
    AgentTool::of::<EmptyPayload>(options::DESCRIPTION, options::GATE),
    AgentTool::of::<read::SessionReadArguments>(read::DESCRIPTION, read::GATE),
    AgentTool::of::<update::SessionUpdateArguments>(update::DESCRIPTION, update::GATE),
    AgentTool::of::<group::SessionGroupArguments>(group::DESCRIPTION, group::GATE),
    AgentTool::of::<start::SessionStartArguments>(start::DESCRIPTION, start::GATE),
    AgentTool::of::<send::SessionSendArguments>(send::DESCRIPTION, send::GATE),
    AgentTool::of::<ask::SessionAskArguments>(ask::DESCRIPTION, ask::GATE),
    AgentTool::of::<wait::SessionWaitArguments>(wait::DESCRIPTION, wait::GATE),
    AgentTool::of::<stop::SessionStopArguments>(stop::DESCRIPTION, stop::GATE),
    AgentTool::of::<remind::SessionRemindArguments>(remind::DESCRIPTION, remind::GATE),
];

/// What a model reads about one tool: its name, the summary line a tool search matches, and the
/// body under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolDescription {
    /// The tool's name, as the model calls it.
    pub name: &'static str,
    /// The description's first line.
    pub summary: &'static str,
    /// The rest of the description: its examples and when to use the tool.
    pub body: &'static str,
}

impl ToolDescription {
    /// The whole description, summary and body joined by one blank line, for a provider that shows
    /// one description.
    pub fn text(&self) -> String {
        if self.body.is_empty() {
            self.summary.to_owned()
        } else {
            format!("{}\n\n{}", self.summary, self.body)
        }
    }
}

/// The words a field's description ends with for a list of paths, since a provider may show the
/// model no lengths or patterns.
pub(crate) fn path_limits() -> String {
    format!("Each 1 to {FILE_PATH_MAX_LEN} characters, with no NUL character.")
}

/// A permission level as the person reads it on screen.
pub(crate) fn permission_level_words(level: PermissionLevel) -> &'static str {
    match level {
        PermissionLevel::Readonly => "Read-only",
        PermissionLevel::Ask => "Ask",
        PermissionLevel::Reviewed => "Reviewed",
        PermissionLevel::Sandboxed => "Sandboxed",
        PermissionLevel::Yolo => "YOLO",
    }
}

/// States in `schema` that an object holds at least one of `members`, the schema's twin of a
/// garde rule asking for one of them.
pub(crate) fn require_one_of(schema: &mut Schema, members: &[&str]) {
    let arms: Vec<Value> = members
        .iter()
        .map(|member| json!({ "type": "object", "required": [member] }))
        .collect();
    schema.insert("anyOf".into(), Value::Array(arms));
}

/// The line a paged result ends with when there is more to read.
pub fn more_trailer(next_cursor: &str) -> String {
    format!("More: next_cursor \"{next_cursor}\"")
}
