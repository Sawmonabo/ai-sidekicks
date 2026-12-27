//! `session_list`: the person's sessions, one line each.

pub use sidekicks_contracts::session::peer::list::{SessionListLine, SessionListState};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::project::{PROJECT_NAME_MAX_LEN, ProjectName};
use sidekicks_contracts::session::name::SESSION_NAME_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;

use crate::tools::gate::CallbackToolGate;
use crate::tools::session::{ToolDescription, text_field};

/// How `session_list` is gated: it only reads what the calling session may already read.
pub const GATE: CallbackToolGate = CallbackToolGate::Read;

/// What a model reads about `session_list`.
pub const DESCRIPTION: ToolDescription = ToolDescription {
    name: "session_list",
    summary: "List the person's sessions: each one's name, id, provider, model, project, \
              computer, whether it is working, idle, waiting on the person or not reachable, or \
              the status its provider reports, and its last message. The session you are in is \
              marked \"this session\".",
    body: "{\"group\": \"auth work\"}\n\nUse it to find a session before you read, message or \
           wait on it. A session started on another computer shows that computer's name.",
};

/// The result when the list holds no session but the caller's.
pub const EMPTY: &str = "No other sessions right now.";

/// `session_list`'s arguments: each narrows the list, and none is required.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionListArguments {
    /// Only sessions in this group.
    #[schemars(description = text_field(
        "Only sessions in this group. Omit for every session.",
        SESSION_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub group: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Only sessions in this project.
    #[schemars(description = text_field(
        "Only sessions in this project, by name. Omit for every project.",
        PROJECT_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "ProjectName")]
    pub project: Option<ProjectName>,
    /// Whether to list the archived sessions instead.
    #[schemars(description = "true lists archived sessions instead. Default false.")]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "sidekicks_contracts::wire::present"
    )]
    #[schemars(with = "bool")]
    pub archived: Option<bool>,
}
