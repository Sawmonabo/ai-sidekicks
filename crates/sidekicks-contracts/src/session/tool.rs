//! Presentation of a session tool call in the conversation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::tool_call::ToolCallId;
use crate::run::id::RunId;
use crate::session::messaging::SessionMessageUpdatedPayload;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;

/// A provider call always has a run and call id. A delivery instead requires
/// a message id, including for composer sends and detached terminal arrivals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SessionToolUpdate {
    /// The invocation and its visible result.
    Call(SessionToolUpdatedPayload),
    /// One endpoint's progress in a session exchange.
    Message(Box<SessionMessageUpdatedPayload>),
}

/// One listed session, including any search preview. Nested reads select the
/// original lines but show only the corresponding entry in the visible body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionOutputItem {
    /// First one-based line in the original result.
    pub first_line: SafeInt<0>,
    /// Last included line in the original result.
    pub last_line: SafeInt<0>,
    /// First UTF-8 byte in the visible body.
    pub start: SafeInt<0>,
    /// Exclusive end in the visible body.
    pub end: SafeInt<0>,
}

/// The visible input and outcome of one session tool, matched to its provider call by id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionToolUpdatedPayload {
    /// The sending run.
    pub run_id: RunId,
    /// The call in that run.
    pub tool_call_id: ToolCallId,
    /// The word the person sees for the tool.
    pub word: String,
    /// The input beside the word.
    pub subject: String,
    /// The outcome or waiting status, once known.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub result: Option<String>,
    /// The details that open below the result.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub body: Option<String>,
    /// Where list and search entries appear in the original result.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<SessionOutputItem>")]
    pub output_items: Option<Vec<SessionOutputItem>>,
    /// UTF-8 byte offset of a settled wait's answer in the displayed result,
    /// before any attachment count. The rest of the answer continues in the body.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub wait_answer_start: Option<SafeInt<0>>,
    /// Start of a background question's answer in its successful task output, in UTF-16
    /// code units. The provider-facing introduction stays in the stored tool result.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub task_answer_start: Option<SafeInt<0>>,
    /// Whether the outcome is a failure.
    pub failed: bool,
}

ts_constants! {
    /// The safe subject projected on a verified session opening without a hosted call update.
    pub const SESSION_TOOL_SUBJECT_PAYLOAD_KEY: &str = "sessionToolSubject";
}

/// The session tool's transcript fields.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/tool",
    doc: "Session tool calls as shown in the conversation.",
    definitions: &[
        Definition::read::<SessionOutputItem>(),
        Definition::read::<SessionToolUpdatedPayload>(),
        Definition::read::<SessionToolUpdate>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
