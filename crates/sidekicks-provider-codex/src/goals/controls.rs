//! Commands against an existing thread. Status changes omit both the objective and the
//! budget so Codex keeps the goal, including its accumulated usage.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::goal::SessionGoalControl;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::search as words;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{RequestUnanswered, goal_failure_refusal};
use sidekicks_provider::driver::session_control::{DriverGoalResult, SessionGoalTarget};

use super::{CodexSessionGoals, HeldGoal, ThreadGoalAnswer, not_applied, prepare_goal, read_goal};
use crate::app_server_protocol::{
    THREAD_GOAL_CLEAR_METHOD, THREAD_GOAL_GET_METHOD, THREAD_GOAL_SET_METHOD,
    ThreadGoalClearParams, ThreadGoalMutationOrigin, ThreadGoalSetParams, ThreadGoalStatus,
};
use crate::config_read::read_feature_switch;
use crate::run::routes::{CodexGoalReplace, CodexGoalReplaceEnd};
use crate::run::start::record::CodexTurnAuthority;
use crate::session::calls::call_codex_session;
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::slots::no_live_session_refusal;
use crate::transport::connection::{
    CodexAnswerHook, CodexAppServerConnection, read_codex_object, unreadable_reply,
};

impl CodexSessionGoals {
    /// Fail a known-disabled independent goal before sending the opening. The actual
    /// mutation repeats the check against the settled thread after start.
    pub(crate) async fn check_initial_goal(&self, session_id: SessionId) -> Result<(), CodexError> {
        self.send(session_id, |_, reading| async move {
            let connection = reading.connection?;
            let _payer = reading
                .service
                .hold_payer(&reading.provider_account_id, &connection)?;
            require_goal_tools(&connection, &reading.thread_id).await
        })
        .await
    }

    /// A read, status change or clear (no control) can only use the selected conversation.
    /// Resuming can dispatch work, so it must pass the same authority check as a new goal.
    pub(super) async fn control(
        &self,
        target: SessionGoalTarget,
        control: Option<SessionGoalControl>,
    ) -> Result<DriverGoalResult, CodexError> {
        let session_id = target.session_id;
        if self.slots.describe_holder(session_id).is_none() {
            return Ok(not_applied("Open the conversation first".to_owned()));
        }
        self.send(session_id, |inbound, reading| async move {
            let (current, _slot) = self.slots.require_live_settled(session_id).await?;
            if !inbound.same_receiver(&current) {
                return Err(no_live_session_refusal(session_id));
            }
            let connection = reading.connection?;
            let _payer = reading
                .service
                .hold_payer(&reading.provider_account_id, &connection)?;
            let thread_id = reading.thread_id;
            let status = match control {
                None => {
                    clear_goal(&connection, thread_id, ClearIntent::Remove(None)).await?;
                    return Ok(DriverGoalResult::Applied {});
                }
                Some(SessionGoalControl::Read) => {
                    let goal = read_goal(&connection, &thread_id).await?;
                    return read_result(goal);
                }
                Some(SessionGoalControl::Pause) => ThreadGoalStatus::Paused,
                Some(SessionGoalControl::Resume) => {
                    require_goal_tools(&connection, &thread_id).await?;
                    if reading.needs_repair
                        || matches!(
                            prepare_goal(&inbound, &connection, &thread_id, None, true).await?,
                            CodexTurnAuthority::ForkOwed
                        )
                    {
                        return Ok(not_applied("Session settings pending".to_owned()));
                    }
                    ThreadGoalStatus::Active
                }
            };
            set_status(&connection, &thread_id, status).await
        })
        .await
    }
}

/// Explain a confirmed command refusal at the driver boundary, where a transport error
/// would lose this detail.
pub(super) fn goal_refused(reason: &'static str) -> CodexError {
    CodexError::Driver(
        goal_failure_refusal(
            &crate::DESCRIPTOR.provider_id(),
            reason,
            RefusalCode::ProviderUnavailable,
            std::io::Error::other(reason),
        )
        .into(),
    )
}

/// Like the native client, require a successful thread feature lookup before activation.
/// A supported switch explicitly turned off blocks activation. An absent row does not.
pub(super) async fn require_goal_tools(
    connection: &CodexAppServerConnection,
    thread_id: &str,
) -> Result<(), CodexError> {
    if read_feature_switch(connection, Some(thread_id.to_owned()), "goals").await? == Some(false) {
        return Err(goal_refused("Goals are disabled in this conversation"));
    }
    Ok(())
}

fn read_result(goal: Option<HeldGoal>) -> Result<DriverGoalResult, CodexError> {
    let text = goal.map_or_else(
        || "No goal set".to_owned(),
        |goal| {
            let state = match goal.status {
                ThreadGoalStatus::Active => "Goal active",
                ThreadGoalStatus::Paused => words::GOAL_PAUSED_LABEL,
                ThreadGoalStatus::Blocked => words::GOAL_BLOCKED_LABEL,
                ThreadGoalStatus::BudgetLimited => words::GOAL_BUDGET_LABEL,
                ThreadGoalStatus::UsageLimited => words::GOAL_USAGE_LABEL,
                ThreadGoalStatus::Complete => words::GOAL_COMPLETED_LABEL,
            };
            format!("{state} · {}", goal.objective.as_str())
        },
    );
    let output = FreeFormText::new(text).map_err(|_| unreadable_reply(THREAD_GOAL_GET_METHOD))?;
    Ok(DriverGoalResult::Read { output })
}

async fn set_status(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    status: ThreadGoalStatus,
) -> Result<DriverGoalResult, CodexError> {
    let params = ThreadGoalSetParams {
        thread_id: thread_id.to_owned(),
        origin: Some(ThreadGoalMutationOrigin::User),
        objective: None,
        token_budget: None,
        status: Some(status),
    };
    let goal = match connection.request(THREAD_GOAL_SET_METHOD, &params).await {
        Ok(answer) => read_codex_object::<ThreadGoalAnswer>(answer.get())
            .and_then(|answer| HeldGoal::read(&answer.goal, thread_id)),
        Err(CodexError::Unanswered { .. }) => None,
        Err(error)
            if matches!(
                &error,
                CodexError::ProviderRequest { method, message, .. }
                    if method == THREAD_GOAL_SET_METHOD && message.ends_with(": no goal exists")
            ) =>
        {
            // A conditional write can miss because a different client replaced the goal.
            if read_goal(connection, thread_id).await?.is_none() {
                return Ok(not_applied("No goal set".to_owned()));
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    // A lost receipt is safe to check, never to resend onto a possibly changed goal.
    let goal = match goal {
        Some(goal) => Some(goal),
        None => read_goal(connection, thread_id).await?,
    };
    Ok(match goal {
        Some(goal) if goal.status == status => DriverGoalResult::Applied {},
        Some(_) => not_applied("Check the current goal with /goal".to_owned()),
        None => not_applied("No goal set".to_owned()),
    })
}

#[derive(Deserialize)]
struct ClearReceipt {
    cleared: bool,
}

/// A replacement needs evidence that this request removed a goal.
pub(super) enum ClearIntent {
    /// A direct clear or a rollback to an empty thread.
    Remove(Option<CodexAnswerHook>),
    /// Never put back an objective that another client removed first.
    Replace,
}

/// A lost receipt during replacement cannot authorize a new set. For a simple removal
/// the current absence of a goal is enough to confirm the requested state.
pub(super) async fn clear_goal(
    connection: &CodexAppServerConnection,
    thread_id: String,
    intent: ClearIntent,
) -> Result<(), CodexError> {
    let params = ThreadGoalClearParams {
        thread_id,
        origin: Some(ThreadGoalMutationOrigin::User),
    };
    let replacing = matches!(intent, ClearIntent::Replace);
    let answer = if let ClearIntent::Remove(Some(hook)) = intent {
        connection
            .request_ordered(THREAD_GOAL_CLEAR_METHOD, &params, hook)
            .await
    } else {
        connection.request(THREAD_GOAL_CLEAR_METHOD, &params).await
    };
    let receipt = answer.and_then(|answer| {
        read_codex_object::<ClearReceipt>(answer.get()).ok_or_else(|| CodexError::Unanswered {
            method: THREAD_GOAL_CLEAR_METHOD.to_owned(),
            cause: CodexUnansweredCause::InvalidReply,
        })
    });
    match receipt {
        Ok(reply) if replacing && !reply.cleared => Err(goal_refused(
            "The previous goal was already cleared · Check with /goal",
        )),
        Ok(_) => Ok(()),
        Err(error @ CodexError::Unanswered { .. }) if !replacing => {
            if read_goal(connection, &params.thread_id).await?.is_some() {
                return Err(error);
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// A set or put-back must answer for the requested thread and values it can restore.
pub(super) fn confirmed_goal(params: &ThreadGoalSetParams, answer: &RawValue) -> Option<HeldGoal> {
    let raw = read_codex_object::<ThreadGoalAnswer>(answer.get())?.goal;
    let goal = HeldGoal::read(&raw, &params.thread_id)?;
    matches_set(&goal, params).then_some(goal)
}

fn matches_set(goal: &HeldGoal, params: &ThreadGoalSetParams) -> bool {
    Some(goal.objective.as_str()) == params.objective.as_deref()
        && Some(&goal.status) == params.status.as_ref()
        && goal.token_budget == params.token_budget
}

impl CodexSessionGoals {
    /// Codex queues its update after answering. A bad set receipt must let the real
    /// notification through once. A put-back stays undrawn through its confirming read.
    pub(super) fn goal_replace_hook(
        &self,
        session_id: SessionId,
        params: &ThreadGoalSetParams,
        refused: Option<CodexGoalReplace>,
    ) -> CodexAnswerHook {
        let routes = Arc::clone(&self.run_routes);
        let params = params.clone();
        Box::new(move |answer| {
            if let Some(goal) = answer.and_then(|reply| confirmed_goal(&params, reply)) {
                routes.await_goal_replace_update(session_id, goal);
            } else if answer.is_none()
                && let Some(refused) = refused
            {
                routes.begin_goal_replace(session_id, refused);
            } else if routes
                .goal_replace(session_id)
                .is_some_and(|replace| replace.end == CodexGoalReplaceEnd::HeldForTurn)
            {
                routes.end_goal_replace(session_id);
            }
        })
    }

    /// Read once on the original connection. Confirm the session is still on that
    /// thread in frame order before releasing a put-back's filter.
    pub(super) async fn confirm_by_read(
        &self,
        inbound: &CodexSessionInboundSender,
        connection: &Arc<CodexAppServerConnection>,
        params: &ThreadGoalSetParams,
    ) -> Result<bool, CodexError> {
        let goal = read_goal(connection, &params.thread_id).await?;
        let reading = call_codex_session(inbound, |reply| CodexSessionCall::ReadSession {
            thread_id: Some(params.thread_id.clone()),
            reply,
        })
        .await?;
        if reading.thread_id != params.thread_id || !Arc::ptr_eq(&reading.connection?, connection) {
            return Err(no_live_session_refusal(inbound.session_id()));
        }
        self.run_routes.end_goal_replace(inbound.session_id());
        Ok(goal.as_ref().is_some_and(|goal| matches_set(goal, params)))
    }

    /// A put-back is confirmed by the provider's answer or one same-thread read.
    pub(super) async fn verify_restore(
        &self,
        inbound: &CodexSessionInboundSender,
        connection: &Arc<CodexAppServerConnection>,
        params: &ThreadGoalSetParams,
        answer: Result<Box<RawValue>, CodexError>,
    ) -> Result<(), CodexError> {
        match answer {
            Ok(reply) if confirmed_goal(params, &reply).is_some() => return Ok(()),
            Ok(_) | Err(CodexError::Unanswered { .. }) => {}
            Err(error) => return Err(error),
        }
        if self.confirm_by_read(inbound, connection, params).await? {
            return Ok(());
        }
        Err(goal_refused(
            "Couldn’t confirm the previous goal · Check with /goal",
        ))
    }
}

/// Codex cannot put usage back. Keep the original cause and unanswered classification
/// while explaining the verified recovery on the caller's refusal.
pub(super) fn restored_error(error: CodexError, paused: Option<&'static str>) -> CodexError {
    let failure = DriverError::from(error);
    let code = match &failure {
        DriverError::Unanswered(error) => error.refusal.code,
        DriverError::Refused(error) => error.code,
        _ => RefusalCode::ProviderUnavailable,
    };
    let recovery = paused.unwrap_or("Previous goal restored · Usage may have reset");
    let unanswered = matches!(failure, DriverError::Unanswered(_));
    let refusal = goal_failure_refusal(&crate::DESCRIPTOR.provider_id(), recovery, code, failure);
    CodexError::Driver(if unanswered {
        RequestUnanswered { refusal }.into()
    } else {
        refusal.into()
    })
}
