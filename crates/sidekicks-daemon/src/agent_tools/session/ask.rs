//! The driver runs one question on a locked-down copy and owns its cleanup.

use std::sync::Arc;

use sidekicks_agent::tools::session::ask::{SessionAskArguments, SessionAskResult, not_asked_self};
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::links::SessionLinkKind;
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
    ) -> ToolResult {
        let other = listing.resolve(
            call,
            &request.session,
            CallerReference::Refused(not_asked_self),
        )?;
        let target = other.session_id()?;
        let terminal_driver = other
            .origin
            .is_typed_in_terminal()
            .then(|| self.providers.lookup(&other.provider))
            .transpose()
            .map_err(tool_error)?;
        let name = other.label();
        let question = request.question.into_string();
        let id = mint_uuid_v7();
        let side_question_id = SideQuestionId::try_from(id).expect("a minted question id");
        let providers = Arc::clone(&self.actions.providers);
        let cursors = Arc::clone(&self.actions.cursors);
        if call.terminal.is_none() && terminal_driver.is_none() {
            links.push(CallbackToolSessionLink {
                source_session_id: call.session_id,
                target_session_id: target,
                kind: SessionLinkKind::Asked,
            });
        }
        let caller = call.clone();
        let ask = async move {
            let answer = if let Some(driver) = terminal_driver {
                super::acting_level(&caller)?;
                driver
                    .ask_terminal_session(target.to_string(), question)
                    .await
            } else {
                let resume = providers
                    .read_stored_resume(target)
                    .await
                    .map_err(tool_error)?
                    .ok_or_else(|| {
                        AgentToolError::Refused(
                            "The session has no conversation to ask about yet.".into(),
                        )
                    })?;
                super::acting_level(&caller)?;
                let _copy = cursors.hold_copy(target, resume.binding_id.clone());
                resume
                    .driver
                    .ask_side_question(AskSideQuestionParams {
                        session_id: target,
                        purpose: SideQuestionPurpose::SessionAsk,
                        binding_id: resume.binding_id,
                        side_question_id,
                        question,
                        resume: Some(resume.resume),
                    })
                    .await
            }
            .map_err(tool_error)?
            .ok_or_else(|| AgentToolError::Refused("The copy ended without answering.".into()))?;
            Ok::<_, AgentToolError>(
                SessionAskResult {
                    name,
                    answer: answer.into_string(),
                }
                .to_string(),
            )
        };
        self.actions.tasks.hold_ask(call, ask).await
    }
}
