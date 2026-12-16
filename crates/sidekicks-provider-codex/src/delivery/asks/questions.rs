//! The questions one Codex ask puts to the person, in its order, for the questions card: an agent's
//! `item/tool/requestUserInput` questions, or a tool server's elicitation form.

use serde_json::{Map, Value};
use sidekicks_contracts::question::{QuestionKind, QuestionOption, QuestionPrompt};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::mcp::elicitation_form::read_elicitation_questions;
use sidekicks_provider::record_readers::read_non_empty_string;

use crate::hooks::agents::AgentHookTarget;
use crate::server_requests::{CodexInboundServerRequest, CodexRoutedMethod};
use crate::session::state::CodexSessionRecord;
use sidekicks_contracts::session::id::SessionId;
use tokio_util::sync::CancellationToken;

/// One `item/tool/requestUserInput` question the card shows, with the id its answer goes under.
pub(crate) struct CodexUserInputQuestion<'params> {
    /// Codex's own id for the question.
    pub(crate) id: &'params str,
    /// The question as the card shows it.
    pub(crate) prompt: QuestionPrompt,
}

/// The questions the ask of `method` asks, from its untrusted `params`, in their order; a
/// user-input question with no id or no question text is skipped, a secret question has no
/// option rows, and one that lists options is a choice where one with none takes typed text.
pub(crate) fn read_codex_question_prompts(
    method: CodexRoutedMethod,
    params: &Value,
) -> Vec<QuestionPrompt> {
    if method == CodexRoutedMethod::ElicitationRequest {
        let server_name = params
            .as_object()
            .and_then(|payload| read_non_empty_string(payload, "serverName"))
            .and_then(|name| NonEmptyText::new(name.to_owned()));
        return read_elicitation_questions(params, server_name);
    }
    read_codex_user_input_questions(params)
        .map(|question| question.prompt)
        .collect()
}

/// The questions of a user-input request's untrusted `params` the card shows, in their order:
/// each with an id and question text. The card's answers pair with these, never with the raw list,
/// so a question left out never moves a later answer onto another id.
pub(crate) fn read_codex_user_input_questions(
    params: &Value,
) -> impl Iterator<Item = CodexUserInputQuestion<'_>> {
    params
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(|question| {
            Some(CodexUserInputQuestion {
                id: read_non_empty_string(question, "id")?,
                prompt: read_user_input_question(question)?,
            })
        })
}

fn read_user_input_question(question: &Map<String, Value>) -> Option<QuestionPrompt> {
    let text = read_text(question, "question")?;
    let secret = question.get("isSecret").and_then(Value::as_bool) == Some(true);
    // A secret question shows a masked field and no option rows, so it takes typed text whatever
    // it lists.
    let lists_options = !secret
        && question
            .get("options")
            .and_then(Value::as_array)
            .is_some_and(|options| !options.is_empty());
    let kind = if lists_options {
        QuestionKind::Choice
    } else {
        QuestionKind::Text
    };
    let options = if secret {
        Vec::new()
    } else {
        question
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter_map(|option| {
                Some(QuestionOption {
                    label: read_text(option, "label")?,
                    description: read_non_empty_string(option, "description").map(str::to_owned),
                    preview: None,
                })
            })
            .collect()
    };
    Some(QuestionPrompt {
        header: read_text(question, "header"),
        text,
        kind,
        heading: None,
        description: None,
        options,
        several_answers: true,
        secret,
        path: false,
        required: None,
        default: None,
        minimum: None,
        maximum: None,
        step: None,
        unit: None,
        placeholder: None,
    })
}

fn read_text(members: &Map<String, Value>, key: &str) -> Option<NonEmptyText> {
    read_non_empty_string(members, key)
        .map(|text| NonEmptyText::new(text.to_owned()).expect("the text holds a character"))
}

/// A card's hold and the handler to tell once Codex has its answer.
pub(super) struct PendingQuestion {
    pub(super) pending_on_turn: Option<String>,
    pub(super) let_go: CancellationToken,
    pub(super) elicitation: Option<ElicitationHook>,
}

/// The tool server and agent that asked, retained only while the card is held.
pub(super) struct ElicitationHook {
    target: AgentHookTarget,
    server: Option<String>,
}

impl ElicitationHook {
    /// Only tool server forms and approval requests can have an elicitation result.
    pub(super) fn of(
        record: &CodexSessionRecord,
        request: &CodexInboundServerRequest,
        params: &Map<String, Value>,
    ) -> Option<Self> {
        if request.method != CodexRoutedMethod::ElicitationRequest {
            return None;
        }
        Some(Self {
            target: AgentHookTarget::on(record, read_non_empty_string(params, "threadId"))?,
            server: read_non_empty_string(params, "serverName").map(str::to_owned),
        })
    }

    /// Sends the answer exactly as Codex received it, including a decline or cancellation.
    pub(super) fn answered(self, mut result: Value) {
        if let Some(server) = self.server {
            result["mcp_server_name"] = Value::from(server);
        }
        self.target.notify("ElicitationResult", result);
    }
}

impl super::CodexAskState {
    /// Removes the hold and cancels its card. An answerer uses the returned handler once.
    pub(super) fn forget_question(
        &mut self,
        session_id: SessionId,
        request_id: &str,
    ) -> Option<ElicitationHook> {
        let pending = self.pending_questions.get_mut(&session_id)?;
        let question = pending.remove(request_id)?;
        question.let_go.cancel();
        if pending.is_empty() {
            self.pending_questions.remove(&session_id);
        }
        question.elicitation
    }
}
