//! The active questions in a session and the last workflow answer still visible there.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{QuestionAskedPayload, QuestionWaitOutcome};
use crate::session::id::SessionId;
use crate::wire::instant::WireInstant;
use crate::workflow::run::id::WorkflowRunId;

/// The session whose questions are shown above its message box.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct QuestionListRequest {
    /// The session.
    pub session_id: SessionId,
}

/// The latest workflow receipt, cleared by another card or the person's next message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum QuestionReceipt {
    /// A workflow form or chat reply settled.
    Wait {
        /// How the wait ended.
        outcome: QuestionWaitOutcome,
        /// When the wait ended.
        #[garde(dive)]
        at: WireInstant,
    },
    /// A chain answered through either view. Its first run keeps the decision and its count.
    Chain {
        /// The first run.
        workflow_run_id: WorkflowRunId,
    },
}

/// The session's active asks in arrival order. Each run question carries its current state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct QuestionListResponse {
    /// The pages of each ask, whether the agent waits or keeps working.
    #[garde(dive)]
    pub questions: Vec<QuestionAskedPayload>,
    /// A workflow answer still visible in the place of its question.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QuestionReceipt")]
    #[garde(dive)]
    pub receipt: Option<QuestionReceipt>,
}
