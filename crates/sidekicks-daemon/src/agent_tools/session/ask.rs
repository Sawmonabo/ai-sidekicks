//! The driver runs one question on a locked-down copy and owns its cleanup.

use std::sync::Arc;

use sidekicks_agent::tools::session::ask::{SessionAskArguments, SessionAskResult, not_asked_self};
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolSessionLink};
use sidekicks_provider::driver::session_control::{AskSideQuestionParams, SideQuestionPurpose};

use super::{
    CallerReference, SessionDirectoryListing, SessionToolExecutor, ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;

impl SessionToolExecutor {
    /// Holds the answer while the provider can wait, then delivers it to the caller once.
    pub(in crate::agent_tools) async fn ask(
        &self,
        call: &CallbackToolInvocation,
        listing: &SessionDirectoryListing,
        request: SessionAskArguments,
        links: &mut Vec<CallbackToolSessionLink>,
        row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let other = listing.resolve(
            call,
            &request.session,
            CallerReference::Refused(not_asked_self),
        )?;
        let target = other.session_id()?;
        let caller = self.actions.tasks.caller_of(call).await?;
        // Only the driver's work may move to the background. Finish looking
        // up the conversation before a handle can count as an accepted ask.
        let hosted = !other.origin.is_typed_in_terminal();
        let (driver, resume) = if hosted {
            let resume = self
                .actions
                .providers
                .read_stored_resume(target)
                .await
                .map_err(tool_error)?
                .ok_or_else(|| {
                    AgentToolError::Refused(
                        "The session has no conversation to ask about yet.".into(),
                    )
                })?;
            (resume.driver, Some((resume.binding_id, resume.resume)))
        } else {
            (
                self.providers.lookup(&other.provider).map_err(tool_error)?,
                None,
            )
        };
        let name = other.label();
        let answer_start = SessionAskResult::answer_start(&name);
        let question = request.question.into_string();
        let cursors = Arc::clone(&self.actions.cursors);
        let invocation = call.clone();
        let ask = async move {
            super::acting_level(&invocation)?;
            let answer = if let Some((binding_id, resume)) = resume {
                let _copy = cursors.hold_copy(target, binding_id.clone());
                let side_question_id =
                    SideQuestionId::try_from(mint_uuid_v7()).expect("a minted question id");
                driver
                    .ask_side_question(AskSideQuestionParams {
                        session_id: target,
                        purpose: SideQuestionPurpose::SessionAsk,
                        binding_id,
                        side_question_id,
                        question,
                        resume: Some(resume),
                    })
                    .await
            } else {
                driver
                    .ask_terminal_session(target.to_string(), question)
                    .await
            }
            .map_err(tool_error)?
            .ok_or_else(|| AgentToolError::Refused("The copy ended without answering.".into()))?;
            Ok::<_, AgentToolError>(SessionAskResult {
                name,
                answer: answer.into_string(),
            })
        };
        let result = match self.actions.tasks.hold_ask(call, caller, ask).await {
            Ok(answer) => {
                let answer = answer?;
                if let Some(row) = row {
                    super::transcript::record_result(row, &answer.answer);
                }
                answer.to_string()
            }
            Err(handle) => {
                // Only the caller receives the handle. The named task already carries the
                // completion and its content through the original tool row.
                if let Some(row) = row {
                    row.task_answer_start = Some(answer_start);
                }
                handle
            }
        };
        if call.terminal.is_none() && other.has_record {
            links.push(CallbackToolSessionLink {
                source_session_id: call.session_id,
                target_session_id: other.hosted_id()?,
                kind: SessionLinkKind::Asked,
            });
        }
        Ok(result)
    }
}
