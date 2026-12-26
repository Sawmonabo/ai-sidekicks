//! The questions one Codex ask puts to the person, in its order, for the questions card: an agent's
//! `item/tool/requestUserInput` questions, or a tool server's elicitation form.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::question::{QuestionKind, QuestionOption, QuestionPrompt};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::question_answers::QUESTION_UNSHOWN_REASON;
use sidekicks_provider::mcp::elicitation_form::read_provider_elicitation;
use sidekicks_provider::port::question::{
    ProviderQuestion, ProviderQuestionWithdrawal, QuestionLinePlace, QuestionTurnError,
    take_question_in_turn,
};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_std::mutex_lock::lock;

use super::attribution::HeldCard;
use super::{CodexAskHandOff, refuse, report_owner_failure};
use crate::hooks::agents::AgentHookTarget;
use crate::server_requests::{
    CodexAnswerSent, CodexInboundServerRequest, CodexRoutedMethod, CodexServerRequestAnswer,
    CodexServerRequestDecision,
};
use crate::session::state::CodexSessionRecord;
use crate::transport::diagnostics::CodexDeliveryPort;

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
fn read_codex_question_prompts(
    method: CodexRoutedMethod,
    params: &Value,
) -> (Vec<QuestionPrompt>, Sha256Hex) {
    let provider = crate::DESCRIPTOR.provider_id();
    if method == CodexRoutedMethod::ElicitationRequest {
        let server_name = params
            .as_object()
            .and_then(|payload| read_non_empty_string(payload, "serverName"))
            .and_then(|name| NonEmptyText::new(name.to_owned()));
        return read_provider_elicitation(&provider, params, server_name);
    }
    let (ids, pages): (Vec<_>, Vec<_>) = read_codex_user_input_questions(params)
        .map(|question| (question.id, question.prompt))
        .unzip();
    let digest = digest_canonical_json(&json!([provider, ids]))
        .expect("a list of provider answer keys has bounded JSON depth");
    (pages, digest)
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

/// A tool server form or approval keeps the original agent target through transport retries.
/// Observe only the final wire result, including a substituted decline.
pub(super) fn observe_answer(
    target: Option<&AgentHookTarget>,
    request: &CodexInboundServerRequest,
    params: &Map<String, Value>,
) -> Option<CodexAnswerSent> {
    if request.method != CodexRoutedMethod::ElicitationRequest {
        return None;
    }
    let target = target?.clone();
    let server = read_non_empty_string(params, "serverName").map(str::to_owned);
    Some(Box::new(move |mut result| {
        if let Some(server) = server {
            result["mcp_server_name"] = Value::from(server);
        }
        target.notify("ElicitationResult", result);
    }))
}

impl super::CodexAskState {
    /// Removes the hold and cancels its card.
    pub(super) fn forget_question(&mut self, session_id: SessionId, request_id: &str) {
        let Some(pending) = self.pending_questions.get_mut(&session_id) else {
            return;
        };
        if let Some(question) = pending.remove(request_id) {
            question.let_go.cancel();
        }
        if pending.is_empty() {
            self.pending_questions.remove(&session_id);
        }
    }
}

impl CodexAskHandOff {
    // Holds a question for the questions card, taken in its run's turn until Codex lets go of it,
    // which its take reads as its asker leaving: its own take withdraws it once its record is
    // written, and its card is withdrawn where it is let go, for a take that already ended; a take
    // that failed while Codex still holds it is answered refused. Codex keeps one user-input
    // question pending per turn, so a second there lets the first go.
    pub(super) fn hand_question(
        &self,
        record: &CodexSessionRecord,
        run_id: RunId,
        request: &CodexInboundServerRequest,
        params: &Map<String, Value>,
        on_sent: Option<CodexAnswerSent>,
    ) -> CodexServerRequestDecision {
        let session_id = record.session_id;
        let provider_account_id = record.provider_account_id.clone();
        let pending_on_turn = (request.method == CodexRoutedMethod::UserInputRequest)
            .then(|| read_non_empty_string(params, "turnId").map(str::to_owned))
            .flatten();
        let Some(question) = HeldCard::hold(record, request, run_id, pending_on_turn) else {
            return refuse("Codex withdrew this question.".to_owned());
        };
        let let_go = question.let_go.clone();
        let connection = question.connection.clone();
        let replaced = {
            let mut state = lock(&self.state);
            let pending = state.pending_questions.entry(session_id).or_default();
            let replaced = question.details.as_deref().and_then(|turn_id| {
                let replaced_id = pending
                    .iter()
                    .find(|(_, question)| question.details.as_deref() == Some(turn_id))
                    .map(|(request_id, _)| request_id.clone())?;
                pending
                    .remove(&replaced_id)
                    .map(|question| (replaced_id, question))
            });
            pending.insert(request.request_id.clone(), question);
            replaced
        };
        if let Some((replaced_id, replaced)) = replaced {
            replaced.let_go.cancel();
            self.withdraw_question_card(session_id, provider_account_id.clone(), replaced_id);
        }
        let Some(port) = self.dependencies.owners.questions.port().cloned() else {
            return CodexServerRequestDecision::Held {
                on_held: None,
                on_sent,
            };
        };
        let (questions, answer_mapping_digest) =
            read_codex_question_prompts(request.method, &Value::Object(params.clone()));
        let question = ProviderQuestion {
            session_id,
            run_id,
            request_id: request.request_id.clone(),
            // JSON preserves the distinction between a numeric id and the same digits as text.
            recovery_request_id: Some(
                serde_json::to_string(&request.wire_id).expect("a JSON-RPC id writes as JSON"),
            ),
            answer_mapping_digest: Some(answer_mapping_digest),
            questions,
            is_agent_waiting: true,
            is_tool_server_form: request.method == CodexRoutedMethod::ElicitationRequest,
        };
        let request_id = question.request_id.clone();
        let state = Arc::clone(&self.state);
        let tasks = self.dependencies.tasks.clone();
        // Asked while the run waits on something else, the question waits on the card for the
        // run; let go meanwhile, it is withdrawn.
        let take_question = move || {
            // Its place in its run's line is taken before its task runs.
            let place = QuestionLinePlace::line_up(question.run_id);
            tasks.spawn(async move {
                let taken = take_question_in_turn(
                    port.as_ref(),
                    question,
                    None,
                    place,
                    let_go.clone().cancelled_owned(),
                )
                .await;
                let Err(error) = taken else {
                    return;
                };
                // One Codex let go of meanwhile is no longer held to answer.
                let is_still_held =
                    matches!(error, QuestionTurnError::Take { .. }) && !let_go.is_cancelled();
                report_owner_failure(
                    Some(provider_account_id.clone()),
                    CodexDeliveryPort::Question,
                    session_id,
                    Box::new(error),
                );
                // Withdrawn from the card by its take, so the agent is answered refused rather
                // than left waiting on a request no card holds.
                if is_still_held
                    && let Some(connection) = connection.upgrade()
                    && connection.holds_request(&request_id)
                {
                    let refusal = CodexServerRequestAnswer::Refuse {
                        reason: QUESTION_UNSHOWN_REASON.to_owned(),
                    };
                    if let Err(error) = connection.answer_final_request(&request_id, &refusal).await
                    {
                        report_owner_failure(
                            Some(provider_account_id),
                            CodexDeliveryPort::Question,
                            session_id,
                            Box::new(error),
                        );
                    } else {
                        lock(&state).forget_question(session_id, &request_id);
                    }
                }
            });
        };
        CodexServerRequestDecision::Held {
            on_sent,
            on_held: Some(Box::new(take_question)),
        }
    }

    pub(super) fn withdraw_question_card(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        request_id: String,
    ) {
        let Some(port) = self.dependencies.owners.questions.port().cloned() else {
            return;
        };
        self.dependencies.tasks.spawn(async move {
            let withdrawal = ProviderQuestionWithdrawal {
                session_id,
                request_id,
            };
            if let Err(error) = port.withdraw_question(withdrawal).await {
                report_owner_failure(
                    Some(provider_account_id),
                    CodexDeliveryPort::Question,
                    session_id,
                    error,
                );
            }
        });
    }
}
