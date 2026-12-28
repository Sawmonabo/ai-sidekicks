//! The driver runs one question on a locked-down copy and owns its cleanup.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::Either;
use sidekicks_agent::tools::session::ask::{SessionAskArguments, SessionAskResult, not_asked_self};
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::callback_tool::{
    CallbackToolInvocation, CallbackToolSessionLink, CallbackToolStanding,
};
use sidekicks_provider::driver::session_control::{AskSideQuestionParams, SideQuestionPurpose};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::ownership;

use super::{
    CallerReference, Selected, SessionDirectoryEntry, SessionDirectoryListing, SessionToolExecutor,
    ToolResult, tool_error,
};
use crate::agent_tools::AgentToolError;
use crate::orchestration::session_directory::SessionDirectory;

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
            &listing.labels(&reports).label(selected.title()),
        )
        .await?;
        let (name, copy, link) = match selected {
            Selected::Peer(selected) => {
                let name = selected.session.line.name.clone();
                let copy = selected.clone().ask_copy(request.question);
                (name, Either::Left(copy), None)
            }
            Selected::Local(other) => {
                let invocation = call.clone();
                let copy = self
                    .prepare_question(other, request.question.into_string(), copy_id, move || {
                        super::acting_level(&invocation).map(drop)
                    })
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
        }
        .boxed();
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

    /// Keep the target admission in the copy itself, including after a background
    /// handoff. Both a local call and an inbound peer still own their own grant.
    pub(super) async fn prepare_question<F>(
        &self,
        other: &SessionDirectoryEntry,
        question: String,
        side_question_id: SideQuestionId,
        authorize: F,
    ) -> ToolResult<impl Future<Output = ToolResult> + Send + 'static + use<F>>
    where
        F: Fn() -> ToolResult<()> + Send + 'static,
    {
        let target = other.session_id()?;
        // A terminal can own a conversation with a hosted record. Its private
        // routing reference is different from the session that can be moved.
        let terminal = other.origin.is_typed_in_terminal();
        let record = (!terminal || other.has_record)
            .then(|| other.hosted_id())
            .transpose()?;
        let admission = match record {
            Some(id) => Some(
                ownership::admit::<AgentToolError>(&self.pool, id)
                    .await?
                    .ok_or_else(|| AgentToolError::Refused(ownership::READ_ONLY.into()))?,
            ),
            None => None,
        };
        let provider = other.provider.clone();
        let expected = other.reference();
        let directory = Arc::clone(&self.directory);
        let pool = Arc::clone(&self.pool);
        let providers = Arc::clone(&self.actions.providers);
        let drivers = Arc::clone(&self.providers);
        let cursors = Arc::clone(&self.actions.cursors);
        // Keep preparation in the original call. Only waiting for a copy should
        // consume the provider's foreground wait or create a background task.
        let prepared = if terminal {
            None
        } else {
            let expected = expected.ok_or_else(no_conversation)?;
            let (leg, address) = read_target(&pool, &directory, target).await?;
            if address != expected {
                return Err(changed());
            }
            Some((
                leg.spawn_config.provider_account_id,
                providers.read_stored_resume(target).await,
            ))
        };
        Ok(async move {
            let _admission = admission;
            let answer = if let Some((mut payer, initial)) = prepared {
                let mut first = Some(initial);
                loop {
                    let attempt = match first.take() {
                        Some(initial) => initial,
                        None => providers.read_stored_resume(target).await,
                    };
                    // The selected address includes the provider, home and native
                    // conversation. A payer change can relaunch that same conversation.
                    let publication = cursors.hold_binding_publication(target).await;
                    let (current, address) = read_target(&pool, &directory, target).await?;
                    if Some(address) != expected {
                        return Err(changed());
                    }
                    authorize()?;
                    if current.spawn_config.provider_account_id != payer {
                        // Discard even a composition failure on the previous payer.
                        payer = current.spawn_config.provider_account_id;
                        continue;
                    }
                    let copy = attempt.map_err(tool_error)?.ok_or_else(no_conversation)?;
                    if copy.binding_id != current.id
                        || Some(&copy.resume.resume_handle) != current.resume_handle.as_ref()
                    {
                        return Err(changed());
                    }
                    if current.spawn_config.provider_account_id != copy.resume.provider_account_id {
                        continue;
                    }
                    let _copy = cursors.hold_copy(target, copy.binding_id.clone());
                    drop(publication);
                    break copy
                        .driver
                        .ask_side_question(AskSideQuestionParams {
                            session_id: target,
                            purpose: SideQuestionPurpose::SessionAsk,
                            binding_id: copy.binding_id,
                            side_question_id,
                            question,
                            resume: Some(copy.resume),
                        })
                        .await;
                }
            } else {
                if let Some(id) = record
                    && Some(read_target(&pool, &directory, id).await?.1) != expected
                {
                    return Err(changed());
                }
                let driver = drivers.lookup(&provider).map_err(tool_error)?;
                authorize()?;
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

async fn read_target(
    pool: &DatabaseReadPool,
    directory: &Arc<SessionDirectory>,
    session_id: SessionId,
) -> ToolResult<(RuntimeBinding, SessionId)> {
    let directory = Arc::clone(directory);
    pool.read(ReadLength::Short, move |reader| {
        let snapshot = reader.unchecked_transaction()?;
        let (lead, address) = directory
            .addressed_lead(&snapshot, session_id)
            .map_err(AgentToolError::failed)?
            .ok_or_else(changed)?;
        Ok::<_, AgentToolError>((lead.binding.ok_or_else(changed)?, address))
    })
    .await
}

fn changed() -> AgentToolError {
    AgentToolError::Refused("The conversation changed. List sessions again.".into())
}

fn no_conversation() -> AgentToolError {
    AgentToolError::Refused("The session has no conversation to ask about yet.".into())
}
