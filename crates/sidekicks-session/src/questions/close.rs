//! A tool server's form closed from its card unanswered, `declined` or `canceled`: its server is
//! sent `decline` or `cancel` with no content through whoever holds its request, then one write
//! settles the record `canceled`, appends `question.canceled` with the person's reason and the
//! device that closed it, and moves the run back to `running`, so the turn keeps running and
//! nothing interrupts it. No answer text and no person's turn are written. A close the tool server
//! keeps for its next ask leaves the question open until that ask takes it. One given while no
//! request holds the question, as after the daemon's restart, settles it at once and is kept as an
//! orphaned reply, which the question asked again or the run's continue takes once, since no
//! process runs the turn. Only a tool server's form is closable.

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::question::{
    QuestionAskedPayload, QuestionCanceledReason, QuestionClose, QuestionId, QuestionResolveState,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::port::question::{QuestionReply, ToolServerAnswerDelivery};
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_store::database::statement::WriteStatement;

use crate::questions::QuestionSettledState;
use crate::questions::orphaned_answers::insert_orphaned_reply_statement;
use crate::questions::resolve::settled_state;
use crate::questions::schema::QuestionState;
use crate::questions::service::{KeptAnswer, QuestionError, QuestionsService, canceled_event};
use crate::questions::store::{QuestionHolder, settle_question_statement};
use crate::run::state_change::{RunStateChange, RunWriteCompanions};

impl QuestionsService {
    /// Closes `question_id` of `session_id`, held by `holder` and asked as `asked`, as `close`
    /// from `device_id` says, once the caller found it open and its agent waiting; the caller
    /// holds the question's lock. Answers `canceled`, the state a settled record reads back, or
    /// `kept` for a close the tool server kept for its next ask, with the session and run of a
    /// close kept orphaned, which the run's continue owes. Refused `question.notClosable` for a
    /// record that is no tool server's form, nothing sent; fails as the send fails, nothing
    /// written, or as the write fails after the close went out.
    pub(super) async fn close_question(
        &self,
        question_id: QuestionId,
        session_id: SessionId,
        holder: &QuestionHolder,
        asked: &QuestionAskedPayload,
        close: QuestionClose,
        device_id: DeviceId,
    ) -> Result<(QuestionResolveState, Option<(SessionId, RunId)>), QuestionError> {
        let run_id = match (holder, asked) {
            (QuestionHolder::Run(run_id), QuestionAskedPayload::Run(asked))
                if asked.is_tool_server_form =>
            {
                *run_id
            }
            _ => return Err(question_not_closable(question_id).into()),
        };
        let reason = canceled_reason(close);
        let Some(held) = self.held_request(&question_id) else {
            // No request holds it, so nothing goes out; the close is kept for the question asked
            // again or the run's continue.
            let orphaned = insert_orphaned_reply_statement(
                question_id,
                session_id,
                run_id,
                &QuestionReply::Close(close),
            );
            let (state, is_orphaned) = self
                .settle_canceled(
                    question_id,
                    session_id,
                    run_id,
                    reason,
                    Some(device_id),
                    vec![orphaned],
                )
                .await?;
            return Ok((state.into(), is_orphaned.then_some((session_id, run_id))));
        };
        let delivery = self
            .send_reply(
                run_id,
                held.request_id,
                &held.answered_by,
                QuestionReply::Close(close),
            )
            .await?;
        let state = match delivery {
            ToolServerAnswerDelivery::Delivered => {
                self.settle_canceled(
                    question_id,
                    session_id,
                    run_id,
                    reason,
                    Some(device_id),
                    Vec::new(),
                )
                .await?
                .0
            }
            ToolServerAnswerDelivery::Kept => {
                if self.keep_answer(&question_id, KeptAnswer::Close { close, device_id }) {
                    return Ok((QuestionResolveState::Kept, None));
                }
                // Let go meanwhile: the question was settled, so its state is read back.
                self.read_state(question_id)
                    .await?
                    .and_then(settled_state)
                    .ok_or(QuestionError::RequestNotHeld { question_id })?
            }
        };
        Ok((state.into(), None))
    }

    /// Settles open `question_id` of `session_id`, which `run_id` waits on, `canceled` for
    /// `reason`, from `device_id` where the person closed it, in the write that moves the run back
    /// to `running`, with `statements` beside it, and lets its request go; answers the state and
    /// whether this write settled it. A write refused because the run's end, an answer or a close
    /// settled it first reads that state back. Fails as the write fails with the question still
    /// open, or as the read fails.
    pub(super) async fn settle_canceled(
        &self,
        question_id: QuestionId,
        session_id: SessionId,
        run_id: RunId,
        reason: QuestionCanceledReason,
        device_id: Option<DeviceId>,
        mut statements: Vec<WriteStatement>,
    ) -> Result<(QuestionSettledState, bool), QuestionError> {
        statements.insert(
            0,
            settle_question_statement(session_id, &question_id, QuestionSettledState::Canceled),
        );
        let canceled = canceled_event(session_id, question_id, reason, device_id)?;
        let moved = self
            .engine
            .transition(
                RunStateChange {
                    expected_state: Some(RunState::WaitingForInput),
                    ..RunStateChange::new(
                        run_id,
                        RunStateEntry::Running {
                            execution_posture: None,
                        },
                    )
                },
                RunWriteCompanions {
                    statements,
                    preceding_events: vec![canceled],
                    ..RunWriteCompanions::default()
                },
            )
            .await;
        let settled = match moved {
            Ok(_run) => (QuestionSettledState::Canceled, true),
            Err(failure) => {
                let stored = self.read_state(question_id).await?;
                if stored == Some(QuestionState::Open) {
                    return Err(failure.into());
                }
                let state = stored
                    .and_then(settled_state)
                    .unwrap_or(QuestionSettledState::Canceled);
                (state, false)
            }
        };
        self.forget_held_request(&question_id);
        Ok(settled)
    }
}

/// Why a question the person closed ended: declined or canceled.
pub(super) fn canceled_reason(close: QuestionClose) -> QuestionCanceledReason {
    match close {
        QuestionClose::Declined => QuestionCanceledReason::Declined,
        QuestionClose::Canceled => QuestionCanceledReason::Canceled,
    }
}

// `question.notClosable` for a question that is no tool server's form, which only an answer
// settles.
fn question_not_closable(question_id: QuestionId) -> DomainError {
    DomainError::new(
        "Only a tool server's form closes unanswered; this question takes an answer",
        RefusalCode::QuestionNotClosable,
    )
    .with_detail(json!({ "questionId": question_id }))
}
