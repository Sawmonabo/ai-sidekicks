//! The active questions in a session and the last workflow answer still visible there.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{CARD_ANSWER_PAGE_SIZE, QuestionAskedPayload, QuestionWaitOutcome};
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::wire::id::{ClientUuid, UuidTextForm};
use crate::wire::instant::WireInstant;
use crate::wire::list::BoundedVec;
use crate::workflow::run::id::WorkflowRunId;

/// Where the card's id is recorded in the session log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum AnswerCardKind {
    /// A permission request or workflow approval.
    Approval,
    /// An agent's question or a tool server's form.
    Question,
    /// A workflow's form or chat reply, addressed by wait id.
    Wait,
    /// A proposed plan.
    Plan,
}

/// One composer card visible before a gap in the session stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnswerCard {
    /// The kind of ask.
    pub kind: AnswerCardKind,
    /// The approval request, question, workflow wait or plan id.
    pub id: UuidTextForm,
}

/// The device that settled a displayed card, read from the session log without the answer text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CardAnswer {
    /// The displayed card.
    pub card: AnswerCard,
    /// The device that answered.
    pub device_id: DeviceId,
    /// Which approval press was accepted, where recorded.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ClientUuid")]
    pub client_resolution_id: Option<ClientUuid>,
}

/// The session whose questions are shown above its message box.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct QuestionListRequest {
    /// The session.
    pub session_id: SessionId,
    /// Cards visible here when the stream lost events. Omitted on ordinary list reads.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "BoundedVec<AnswerCard, 1, CARD_ANSWER_PAGE_SIZE>")]
    pub displayed: Option<BoundedVec<AnswerCard, 1, CARD_ANSWER_PAGE_SIZE>>,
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
        /// The wait whose card this replaces.
        wait_id: UuidTextForm,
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
    /// Committed device answers to the displayed cards, in log order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<CardAnswer>,
}
