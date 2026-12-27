//! The session's open questions and the one call that answers them. A held question on either
//! provider, a tool server's question and a workflow step waiting for a form or a chat reply all
//! become one question record the screen renders (`question.asked`), answered by one call
//! (`question.resolve`), which also closes a tool server's form unanswered. The daemon holds an
//! agent's or a tool server's question with no timer, and a workflow wait's question ends with its
//! wait (`question.wait.settled`); each card is rebuilt on a reload and on every linked device, the
//! first answer or close settles it everywhere, and a later call reads back the settled state
//! rather than applying again.
//!
//! A secret answer is delivered and never stored: it reaches no event payload, no projection and
//! no artifact, and the person's turn records only that a secret was answered.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{IntoStaticStr, VariantArray};

use crate::free_form_string::FilesystemPath;
use crate::internal::branded::branded_uuid_id;
use crate::method::methods;
use crate::workflow::run::step::record::WorkflowStepKey;

mod list;
use crate::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use crate::release_manifest::Sha256Hex;
use crate::run::id::RunId;
use crate::session::id::SessionId;
use crate::trust_statement::DeviceId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::Never;
use crate::wire::id::UuidTextForm;
use crate::wire::list::BoundedVec;
use crate::wire::number::Number;
use crate::wire::record::JsonRecord;
use crate::wire::text::{FreeFormText, NonEmptyText, is_ecmascript_whitespace};
pub use list::{
    AnswerCard, AnswerCardKind, CardAnswer, QuestionListRequest, QuestionListResponse,
    QuestionReceipt,
};

ts_constants! {
    /// Maximum displayed cards whose answers can be recovered together after a stream gap.
    pub const CARD_ANSWER_PAGE_SIZE: usize = 128;
}

branded_uuid_id! {
    /// The daemon-minted id of one question record.
    QuestionId
}

/// One option row; `preview` is present only where the provider attached one to the option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionOption {
    /// The option's label.
    pub label: NonEmptyText,
    /// What it means.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub description: Option<String>,
    /// What picking it would look like.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub preview: Option<String>,
}

/// The kind of answer a question takes, as its provider sent it: a pick among its options, typed
/// text, a number, a whole number or a yes-or-no. Only a tool server's or a workflow form wait's
/// field is a whole number or a yes-or-no, where its schema types the field so; a workflow reply
/// wait's page and a path question are text.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum QuestionKind {
    /// A pick among the question's options, or typed text beside them.
    Choice,
    /// Typed text.
    Text,
    /// A number.
    Number,
    /// A whole number.
    Integer,
    /// Yes or no.
    Flag,
    /// A server asks the person to finish a step at the web address in the description.
    Url,
}

impl QuestionKind {
    /// Whether the question takes a number, and so may carry a range, a step and a unit.
    pub fn is_numeric(self) -> bool {
        match self {
            Self::Number | Self::Integer => true,
            Self::Choice | Self::Text | Self::Flag | Self::Url => false,
        }
    }
}

/// States in the schema that a secret question has no option rows, that a path question has no
/// option rows, is not secret and is of the text kind, and that a question of a kind
/// [`QuestionKind::is_numeric`] does not take carries no range, step or unit.
fn add_question_prompt_rules(schema: &mut schemars::Schema) {
    let other_kinds: Vec<serde_json::Value> = QuestionKind::VARIANTS
        .iter()
        .filter(|kind| !kind.is_numeric())
        .map(|kind| serde_json::to_value(kind).expect("a kind serializes as its name"))
        .collect();
    let text_kind =
        serde_json::to_value(QuestionKind::Text).expect("a kind serializes as its name");
    schema.insert(
        "allOf".into(),
        serde_json::json!([
            {
                "if": {
                    "type": "object",
                    "properties": { "secret": { "const": true } },
                    "required": ["secret"],
                },
                "then": {
                    "type": "object",
                    "properties": { "options": { "type": "array", "maxItems": 0 } },
                },
            },
            {
                "if": {
                    "type": "object",
                    "properties": { "path": { "const": true } },
                    "required": ["path"],
                },
                "then": {
                    "type": "object",
                    "properties": {
                        "options": { "type": "array", "maxItems": 0 },
                        "secret": { "const": false },
                        "kind": { "const": text_kind },
                    },
                },
            },
            {
                "if": {
                    "type": "object",
                    "properties": { "kind": { "enum": other_kinds } },
                    "required": ["kind"],
                },
                "then": {
                    "type": "object",
                    "properties": {
                        "minimum": false,
                        "maximum": false,
                        "step": false,
                        "unit": false,
                    },
                },
            },
        ]),
    );
}

/// The finite decimal number typed `text` spells around its whitespace, or `None` for blank text,
/// any other text, and an infinity or `NaN`: what a number question takes as typed text.
pub fn read_typed_number(text: &str) -> Option<f64> {
    text.trim_matches(is_ecmascript_whitespace)
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

/// The yes or no typed `text` spells around its whitespace, `true` or `false`, or `None` for any
/// other text: what a flag question takes as typed text.
pub fn read_typed_flag(text: &str) -> Option<bool> {
    match text.trim_matches(is_ecmascript_whitespace) {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// The answer a form field starts from, as the form declared it: the label of the option it
/// preselects (several labels on a field of several picks), or a typed field's value in its own
/// type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum QuestionDefault {
    /// One option's label, or a text field's value.
    Text(String),
    /// A number field's value.
    Number(Number),
    /// A yes-or-no field's value.
    Flag(bool),
    /// The labels a field of several picks preselects.
    Labels(Vec<NonEmptyText>),
}

/// One question of the record, one page of the card. A secret question takes a masked answer and
/// has no option rows; a path question takes a folder picked with the platform's chooser, has no
/// option rows, is not secret and is of the text kind; only a number question carries a range, a
/// step or a unit, and its smallest number is at most its largest; a question with option rows
/// starts from its own options, which the schema states as `defaultAmongOptions`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(extend("defaultAmongOptions" = true))]
#[schemars(transform = add_question_prompt_rules)]
pub struct QuestionPrompt {
    /// The agent's own short header, a tool server's name, or a workflow's name.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub header: Option<NonEmptyText>,
    /// The question.
    pub text: NonEmptyText,
    /// The kind of answer the question takes.
    pub kind: QuestionKind,
    /// The summary line, where the agent sent one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub heading: Option<NonEmptyText>,
    /// The question's own helper line, drawn faint under its text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub description: Option<NonEmptyText>,
    /// The option rows; empty on a secret question.
    pub options: Vec<QuestionOption>,
    /// The provider's own reading of whether several picks go back together.
    pub several_answers: bool,
    /// Whether the answer is masked and never stored.
    pub secret: bool,
    /// Whether the answer is a folder picked with the platform's own chooser, never typed: a
    /// workflow form's `path` field sets it, and such a question takes only a path or a skip;
    /// absent reads false.
    #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
    pub path: bool,
    /// Whether the form must have this field answered. A tool server's form field and a workflow
    /// wait's question set it; a producer that sets it on a question with options makes that
    /// question refuse typed text, and a question with it true takes no skip.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub required: Option<bool>,
    /// The answer the field starts from, present only where the form declared one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "QuestionDefault")]
    pub default: Option<QuestionDefault>,
    /// The smallest number a numeric field takes, where the form bounds it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Number", extend("maximum" = { "$data": "1/maximum" }))]
    pub minimum: Option<Number>,
    /// The largest number a numeric field takes, where the form bounds it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Number")]
    pub maximum: Option<Number>,
    /// How far the arrow keys move a number field, where the question sets it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Number")]
    pub step: Option<Number>,
    /// A short unit drawn as a suffix inside a number field, where the question sets one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub unit: Option<NonEmptyText>,
    /// A text field's faint hint while it is empty, where the question sets one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "NonEmptyText")]
    pub placeholder: Option<NonEmptyText>,
}

/// Each rule a prompt keeps, reported at the member that breaks it: option rows on a secret or a
/// path question at `options`, a secret path question at `secret`, a path question of a kind other
/// than text at `kind`, a range, step or unit on a question that takes no number at that
/// member, a largest number below the smallest at `maximum`, and a default that is not one of the
/// prompt's own options at `default`.
impl garde::Validate for QuestionPrompt {
    type Context = ();

    fn validate_into(
        &self,
        (): &Self::Context,
        parent: &mut dyn FnMut() -> garde::Path,
        report: &mut garde::Report,
    ) {
        if self.secret && !self.options.is_empty() {
            report.append(
                parent().join("options"),
                garde::Error::new("a secret question draws a masked field and no option rows"),
            );
        }
        if !self.kind.is_numeric() {
            let numeric_members = [
                ("minimum", self.minimum.is_some()),
                ("maximum", self.maximum.is_some()),
                ("step", self.step.is_some()),
                ("unit", self.unit.is_some()),
            ];
            for (member, is_set) in numeric_members {
                if is_set {
                    report.append(
                        parent().join(member),
                        garde::Error::new(
                            "only a number question carries a range, a step or a unit",
                        ),
                    );
                }
            }
        }
        if self.path && !self.options.is_empty() {
            report.append(
                parent().join("options"),
                garde::Error::new("a path question draws the folder chooser and no option rows"),
            );
        }
        if self.path && self.secret {
            report.append(
                parent().join("secret"),
                garde::Error::new("a path question takes a picked folder, never a masked answer"),
            );
        }
        if self.path && self.kind != QuestionKind::Text {
            report.append(
                parent().join("kind"),
                garde::Error::new("a path question is of the text kind"),
            );
        }
        if let (Some(minimum), Some(maximum)) = (self.minimum, self.maximum)
            && minimum > maximum
        {
            report.append(
                parent().join("maximum"),
                garde::Error::new("a field's largest number is below its smallest"),
            );
        }
        let default_labels: Vec<&str> = match &self.default {
            Some(QuestionDefault::Text(label)) => vec![label.as_str()],
            Some(QuestionDefault::Labels(labels)) => {
                labels.iter().map(NonEmptyText::as_str).collect()
            }
            Some(QuestionDefault::Number(_) | QuestionDefault::Flag(_)) | None => Vec::new(),
        };
        let is_own_option = |label: &&str| {
            self.options
                .iter()
                .any(|option| option.label.as_str() == *label)
        };
        if !self.options.is_empty() && !default_labels.iter().all(is_own_option) {
            report.append(
                parent().join("default"),
                garde::Error::new("a question with option rows starts from one of its own options"),
            );
        }
    }
}

/// Declares one form of the `question.asked` payload: what it waits on, then the members both
/// forms share.
macro_rules! question_asked {
    ($(#[doc = $doc:literal])+ pub struct $name:ident { $($own:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        #[garde(allow_unvalidated)]
        pub struct $name {
            /// The question.
            pub question_id: QuestionId,
            /// The session.
            pub session_id: SessionId,
            $($own)*
            /// False only on a question the agent does not wait for: its run keeps running, no card
            /// of its own is raised, and the admission of the queued message naming it as
            /// `answersQuestionId` marks it answered.
            pub is_agent_waiting: bool,
            /// Every question of the record in page order, so a rebuilt card pages through them
            /// with no further read.
            #[garde(dive)]
            pub questions: BoundedVec<QuestionPrompt, 1, { usize::MAX }>,
        }
    };
}

/// Where a run's question record stands when it is written: open, answerable at once; or waiting
/// for its run, asked while the run was not running, which the card shows greyed under the line
/// `Waiting for the run` until `question.opened` makes it answerable, in the order its run's
/// questions came.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuestionAskedState {
    /// Answerable at once; its run waits on it.
    Open,
    /// Waiting for its run to read running before it is answerable.
    WaitingForRun,
}

question_asked! {
    /// An agent's or a tool server's question, held by its run.
    pub struct RunQuestionAskedPayload {
        /// The run that waits.
        pub run_id: RunId,
        /// Whether the question is answerable at once or waits for its run.
        pub state: QuestionAskedState,
        /// The provider's own id of the request the question came on, by which a request the
        /// provider sends again after the daemon's restart finds its record; absent where the id
        /// is longer than a provider handle.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
        pub provider_request_id: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
        /// The digest of the provider's ordered answer keys and choice mappings.
        /// Recovery compares it alongside the displayed questions.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Sha256Hex")]
        pub answer_mapping_digest: Option<Sha256Hex>,
        /// Only a workflow step's question names a wait.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub wait_id: Option<Never>,
        /// Only a workflow form wait's question carries its fields' schema.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub form_schema: Option<Never>,
        /// Whether the question is a tool server's form, the one record a close settles and whose
        /// card offers `Accept`, `Decline` and `Cancel`; absent reads false.
        #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
        pub is_tool_server_form: bool,
    }
}

question_asked! {
    /// A workflow step's question, held by its wait.
    pub struct WaitQuestionAskedPayload {
        /// Only an agent's or a tool server's question names a run.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub run_id: Option<Never>,
        /// A workflow wait has no provider answer mapping.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub answer_mapping_digest: Option<Never>,
        /// The workflow wait.
        pub wait_id: UuidTextForm,
        /// Only a run's question can wait for its run; a workflow wait's is open at once.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub state: Option<Never>,
        /// A form wait's fields as a JSON Schema, by which its answers go back keyed by each
        /// field's id; absent on a reply wait.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "JsonRecord")]
        pub form_schema: Option<JsonRecord>,
        /// The form's execution, for the same draft, folder picks and submission in either view.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "WorkflowStepKey")]
        #[garde(dive)]
        pub form_step: Option<WorkflowStepKey>,
        /// Only a run's question is a tool server's form.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        pub is_tool_server_form: Option<Never>,
    }
}

/// The `question.asked` payload: exactly one of `runId` and `waitId` names what is waiting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum QuestionAskedPayload {
    /// Held by a run.
    Run(#[garde(dive)] RunQuestionAskedPayload),
    /// Held by a workflow wait.
    Wait(#[garde(dive)] WaitQuestionAskedPayload),
}

/// `question.opened`: a question waiting for its run became answerable once the run read running,
/// in the write that moves the run to `waitingForInput` on it, so its card is no longer greyed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionOpenedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The question.
    pub question_id: QuestionId,
}

/// Why an open question ended unanswered: its turn was interrupted, its provider withdrew the
/// request, its run ended, a restart of the background service among the ways a run ends, or the
/// person closed a tool server's form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuestionCanceledReason {
    /// Its turn was interrupted.
    Interrupted,
    /// The provider withdrew the request.
    Withdrawn,
    /// Its run ended.
    RunEnded,
    /// The person declined the tool server's form.
    Declined,
    /// The person canceled the tool server's form.
    Canceled,
}

/// `question.canceled`: an open question, or one waiting for its run, ended unanswered, by its
/// turn, its provider or its run, or by the person closing a tool server's form, so its card stays
/// closed after a reload and on every device, and no `user.message.sent` is written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionCanceledPayload {
    /// The session.
    pub session_id: SessionId,
    /// The question.
    pub question_id: QuestionId,
    /// Why it ended.
    pub reason: QuestionCanceledReason,
    /// The device that closed the tool server's form; absent where its turn, its provider or its
    /// run ended it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DeviceId")]
    pub device_id: Option<DeviceId>,
}

/// How a workflow wait's question was settled: answered, timed out at its step's own `Timeout`, or
/// ended unanswered by its run's end or its branch's cancel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuestionWaitOutcome {
    /// The first answer, through the card or the run's step panel, settled the wait.
    Answered,
    /// The step's own `Timeout` came first.
    TimedOut,
    /// Its run ended or its branch was canceled before an answer came.
    Ended,
}

/// `question.wait.settled`: the write that ended a workflow form or reply wait settled the
/// question its wait holds, so its card closes on every open copy and stays closed after a reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuestionWaitSettledPayload {
    /// The session.
    pub session_id: SessionId,
    /// The workflow wait whose question is settled.
    pub wait_id: UuidTextForm,
    /// How the wait ended.
    pub outcome: QuestionWaitOutcome,
    /// The device whose answer settled the wait. A timeout or a stopped run has no answerer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DeviceId")]
    pub device_id: Option<DeviceId>,
}

/// The answer to one question: the picked labels, typed text, a secret, a picked folder's path, or
/// a skip; each question takes exactly one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum QuestionAnswer {
    /// The picked options.
    Picked {
        /// Their labels.
        labels: BoundedVec<NonEmptyText, 1, { usize::MAX }>,
    },
    /// Typed text.
    Typed {
        /// The text.
        text: NonEmptyText,
    },
    /// A secret, delivered and never stored.
    Secret {
        /// The secret.
        value: NonEmptyText,
    },
    /// A folder picked with the platform's own chooser: the page sends the chooser's file token,
    /// and the desktop's main process puts the path it stands for in its place.
    Path {
        /// The folder's path.
        path: FilesystemPath,
    },
    /// Skipped.
    Skipped {},
}

/// How a person closes a tool server's form unanswered: `Decline`, or `Cancel` and Esc. Its server
/// is sent `decline` or `cancel` with no content, and the turn keeps running.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    JsonSchema,
    IntoStaticStr,
    VariantArray,
)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub enum QuestionClose {
    /// Declined: the person says no to the form.
    Declined,
    /// Canceled: the person dismissed the form without a choice.
    Canceled,
}

/// `question.resolve`'s answers: every answer at once, one per question in the record's own
/// order. The daemon refuses a list that does not answer every question rather than applying
/// half of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct QuestionAnswersRequest {
    /// The question.
    pub question_id: QuestionId,
    /// The answers.
    pub answers: BoundedVec<QuestionAnswer, 1, { usize::MAX }>,
    /// Only a close names how the form closed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub close: Option<Never>,
}

/// `question.resolve`'s close of a tool server's form, unanswered; the daemon refuses a close of
/// any other question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(inline)]
#[garde(allow_unvalidated)]
pub struct QuestionCloseRequest {
    /// The question.
    pub question_id: QuestionId,
    /// Only an answer carries answers.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Never")]
    pub answers: Option<Never>,
    /// How the person closed the form.
    pub close: QuestionClose,
}

/// `question.resolve`: the request either answers every question of the record or closes a tool
/// server's form unanswered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
pub enum QuestionResolveRequest {
    /// Every answer at once.
    Answers(#[garde(dive)] QuestionAnswersRequest),
    /// A tool server's form closed unanswered.
    Close(#[garde(dive)] QuestionCloseRequest),
}

impl QuestionResolveRequest {
    /// The question the request answers or closes.
    pub fn question_id(&self) -> QuestionId {
        match self {
            Self::Answers(request) => request.question_id,
            Self::Close(request) => request.question_id,
        }
    }
}

/// The state `question.resolve` replies with: the record answered or ended unanswered, or the
/// reply kept for the tool server's next ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuestionResolveState {
    /// Answered.
    Answered,
    /// Ended unanswered: closed by the person, or canceled with the turn that held it.
    Canceled,
    /// The reply is kept for the tool server's next ask; the question stays open.
    Kept,
}

/// The `question.resolve` result: the record's settled state, or the kept reply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct QuestionResolveResponse {
    /// The question.
    pub question_id: QuestionId,
    /// The record's settled state, or `kept` for a reply kept for the tool server's next ask.
    pub state: QuestionResolveState,
}

/// Why `question.answerInvalid` refused one answer, carried as its `reason`: a secret for a plain
/// question, a path for a question that takes none, a label the question does not offer, several
/// labels for a question that takes one, typed text for a question that takes only its options,
/// typed text that is not a value of the question's kind (a number, a whole number or a flag), a
/// skip of a field its form requires (a workflow wait's required question or a tool server's
/// required field), or a value its workflow form field does not take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum QuestionAnswerInvalidReason {
    /// A secret for a question that is not secret, or anything but a secret or a skip for one that
    /// is.
    SecretOnPlain,
    /// A path for a question that is not a path question, or anything but a path or a skip for
    /// one that is.
    PathOnPlain,
    /// A label the question does not offer.
    LabelNotOffered,
    /// Several labels for a question that takes one.
    SeveralOnSingle,
    /// Typed text for a question that takes only its options.
    TextOnChoice,
    /// Typed text that is not a number for a question that takes a number.
    NotANumber,
    /// Typed text that is a number but not a whole one for a question that takes a whole number.
    NotAWholeNumber,
    /// Typed text that is neither `true` nor `false` for a yes-or-no question.
    NotAFlag,
    /// A skip of a field its form requires: a workflow wait's required question or a tool
    /// server's required field.
    SkipOnRequired,
    /// A value its workflow form field's schema does not take once the kind check passed it: out
    /// of its bounds or another limit the field sets, or a required field left out. Typed text that
    /// is no value of the field's kind is refused by the kind first.
    FieldValueInvalid,
}

methods! {
    /// The `question.*` methods a client calls.
    pub const QUESTION_METHOD_DESCRIPTORS = [
        /// Reads the open questions and the most recent workflow reply still on screen.
        QuestionList = query "question.list" {
            mutating: false,
            params: QuestionListRequest,
            result: QuestionListResponse,
            refusals: [SessionNotFound],
        },
        /// Answers every question of one record, or closes a tool server's form unanswered.
        QuestionResolve = mutation "question.resolve" {
            mutating: true,
            params: QuestionResolveRequest,
            result: QuestionResolveResponse,
            refusals: [
                QuestionNotFound,
                QuestionNotWaiting,
                QuestionNotClosable,
                QuestionWaitingForRun,
                QuestionWaitNotHeld,
                QuestionAnswersIncomplete,
                QuestionAnswerInvalid,
            ],
        },
    ];
}

/// The TypeScript module of the question record.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "question",
    doc: "Open questions, their answers and the last workflow receipt in a session.",
    definitions: &[
        Definition::read::<QuestionId>(),
        Definition::read::<QuestionOption>(),
        Definition::read::<QuestionKind>(),
        Definition::read::<QuestionDefault>(),
        Definition::read::<QuestionPrompt>(),
        Definition::read::<QuestionAskedState>(),
        Definition::read::<QuestionAskedPayload>(),
        Definition::read::<QuestionOpenedPayload>(),
        Definition::read::<QuestionCanceledReason>(),
        Definition::read::<QuestionCanceledPayload>(),
        Definition::read::<QuestionWaitOutcome>(),
        Definition::read::<QuestionWaitSettledPayload>(),
        Definition::read::<QuestionAnswer>(),
        Definition::read::<QuestionAnswerInvalidReason>(),
        Definition::read::<QuestionClose>(),
        Definition::read::<QuestionResolveRequest>(),
        Definition::read::<QuestionResolveState>(),
        Definition::read::<QuestionResolveResponse>(),
        Definition::read::<AnswerCardKind>(),
        Definition::read::<AnswerCard>(),
        Definition::read::<CardAnswer>(),
        Definition::read::<QuestionListRequest>(),
        Definition::read::<QuestionReceipt>(),
        Definition::read::<QuestionListResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&QUESTION_METHOD_DESCRIPTORS],
};
