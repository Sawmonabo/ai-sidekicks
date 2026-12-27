//! The driver runs one question on a locked-down copy and owns its cleanup.

use std::sync::Arc;

use futures::future::Either;
use sidekicks_agent::tools::session::ask::{SessionAskArguments, SessionAskResult, not_asked_self};
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolSessionLink, CallbackToolStanding,
};
use sidekicks_provider::driver::session_control::{AskSideQuestionParams, SideQuestionPurpose};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{
    CallerReference, Selected, SessionDirectoryEntry, SessionDirectoryListing, SessionToolExecutor,
    ToolResult, tool_error,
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
        mut row: Option<&mut SessionToolUpdatedPayload>,
    ) -> ToolResult {
        let reports = if request.session.as_str() == call.session_id.text().as_str() {
            super::remote::Reports::default()
        } else {
            self.reports(call).await?
        };
        let caller = self.actions.tasks.caller_of(call).await?;
        // The same copy id becomes the handle if this question outlives its call.
        let copy_id = SideQuestionId::try_from(mint_uuid_v7()).expect("a minted question id");
        let selected = listing.select(
            &reports,
            &call.session_id,
            &request.session,
            CallerReference::Refused(not_asked_self),
        )?;
        self.address_row(
            call,
            row.as_deref_mut(),
            listing.labels(&reports).label(selected.title()),
        )
        .await?;
        let (name, copy, link) = match selected {
            Selected::Peer(selected) => {
                let name = selected.session.line.name.clone();
                let copy = selected.clone().ask_copy(request.question);
                (name, Either::Left(copy), None)
            }
            Selected::Local(other) => {
                let copy = self
                    .prepare_question(other, request.question.into_string(), copy_id)
                    .await?;
                let link = if call.terminal.is_none() && other.has_record {
                    Some(other.hosted_id()?)
                } else {
                    None
                };
                (other.label().to_owned(), Either::Right(copy), link)
            }
        };
        // A background task retains only its chosen computer. Its cancellation drops
        // the one outstanding request, including after the original tool call returns.
        drop(reports);
        let answer_start = SessionAskResult::answer_start(&name);
        let invocation = call.clone();
        let ask = async move {
            super::acting_level(&invocation)?;
            Ok(SessionAskResult {
                name,
                answer: copy.await?,
            })
        };
        // A withdrawn permission stops the foreground wait. After a handoff the
        // existing task owns the copy and its stop request.
        let held = tokio::select! {
            biased;
            () = super::remote::discovery::until_lost(call.standing.as_ref()) =>
                return Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())),
            result = self.actions.tasks.hold_ask(call, caller, copy_id, ask) => result,
        };
        let result = match held {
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
        if let Some(target_session_id) = link {
            links.push(CallbackToolSessionLink {
                source_session_id: call.session_id,
                target_session_id,
                kind: SessionLinkKind::Asked,
            });
        }
        Ok(result)
    }

    /// Resolve the owner's driver and original conversation before starting any
    /// work. Both local and peer questions use the same restricted copy.
    pub(super) async fn prepare_question(
        &self,
        other: &SessionDirectoryEntry,
        question: String,
        side_question_id: SideQuestionId,
    ) -> ToolResult<impl Future<Output = ToolResult> + Send + 'static + use<>> {
        let target = other.session_id()?;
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
            // Composition may have overlapped a move to a different conversation
            // or payer. Check the same leg and address before handing it to the driver.
            let directory = Arc::clone(&self.directory);
            let binding = resume.binding_id.clone();
            let payer = resume.resume.provider_account_id.clone();
            let expected = other.reference();
            let current = self
                .pool
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    let selected = directory
                        .addressed_lead(&snapshot, target)
                        .map_err(AgentToolError::failed)?;
                    Ok::<_, AgentToolError>(selected.is_some_and(|(lead, conversation)| {
                        Some(conversation) == expected
                            && lead.binding.is_some_and(|leg| {
                                leg.id == binding && leg.spawn_config.provider_account_id == payer
                            })
                    }))
                })
                .await?;
            if !current {
                return Err(AgentToolError::Refused(
                    "The conversation changed. List sessions again.".into(),
                ));
            }
            (resume.driver, Some((resume.binding_id, resume.resume)))
        } else {
            (
                self.providers.lookup(&other.provider).map_err(tool_error)?,
                None,
            )
        };
        let cursors = Arc::clone(&self.actions.cursors);
        Ok(async move {
            let answer = if let Some((binding_id, resume)) = resume {
                let _copy = cursors.hold_copy(target, binding_id.clone());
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
            Ok(answer.into_string())
        })
    }
}
