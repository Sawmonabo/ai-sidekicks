//! Commands against an existing thread. Status changes omit both the objective and the
//! budget so Codex keeps the goal, including its accumulated usage.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::goal::{SessionGoalControl, SessionGoalEdit};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::search as words;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::{RequestUnanswered, actionable_refusal};
use sidekicks_provider::driver::ports::{GoalConversation, StartAccount};
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, GoalCommands, SessionGoalAction, SessionGoalTarget,
};
use sidekicks_provider::run::delivery::GoalObservation;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use tokio::time::Instant;

use super::{CodexSessionGoals, HeldGoal, not_applied, prepare_goal};
use crate::app_server_protocol::{
    THREAD_GOAL_CLEAR_METHOD, THREAD_GOAL_GET_METHOD, THREAD_GOAL_SET_METHOD,
    ThreadGoalClearParams, ThreadGoalGetParams, ThreadGoalMutationOrigin, ThreadGoalStatus,
};
use crate::config_read::read_feature_switch;
use crate::delivery::frames::CodexFrameDelivery;
use crate::lifecycle::{CodexDriver, CodexDriverParts};
use crate::run::routes::{CodexGoalReplace, CodexGoalReplaceEnd};
use crate::run::start::record::CodexTurnAuthority;
use crate::service::home::CodexConversationHome;
use crate::session::calls::{CodexSessionReading, call_codex_session};
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::slots::no_live_session_refusal;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAnswerHook, CodexAppServerConnection, CodexRequests,
    read_codex_object, unreadable_reply, unreadable_reply_detail,
};

impl GoalCommands for CodexDriver {
    fn native_goal_command(&self, argument: &str) -> Option<SessionGoalAction> {
        if argument.eq_ignore_ascii_case("clear") {
            Some(SessionGoalAction::Clear)
        } else if argument.eq_ignore_ascii_case("edit") {
            Some(SessionGoalAction::OpenEditor)
        } else {
            None
        }
    }
}

/// Codex distinguishes an omitted budget (keep) from a null edit budget (use current policy).
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ThreadGoalSetParams {
    /// The original conversation.
    pub(super) thread_id: String,
    /// Only an explicit user action authorizes an objective.
    pub(super) origin: ThreadGoalMutationOrigin,
    /// Omitted for pause and resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) objective: Option<String>,
    /// The requested status.
    pub(super) status: ThreadGoalStatus,
    /// The native budget, including explicit null on an unbudgeted edit.
    #[serde(skip_serializing_if = "GoalBudget::omitted")]
    pub(super) token_budget: GoalBudget,
}

/// The same omitted member can request native policy on a new goal or require
/// an exact unbudgeted restoration. Keep that distinction through confirmation.
#[derive(Clone, Serialize)]
#[serde(untagged)]
pub(super) enum GoalBudget {
    /// Leave the service default or the current goal's budget alone.
    Default,
    /// Only an exact match can confirm recovery of the previous goal.
    Restore(Option<i64>),
    /// Send the current budget, including explicit null for native policy.
    Edit(Option<i64>),
}

impl GoalBudget {
    fn omitted(&self) -> bool {
        matches!(self, Self::Default | Self::Restore(None))
    }

    fn accepts(&self, budget: Option<i64>) -> bool {
        match self {
            Self::Default | Self::Edit(None) => true,
            Self::Restore(previous) | Self::Edit(previous) => budget == *previous,
        }
    }
}

/// A command on an existing conversation, never a replacement objective.
pub(super) enum Command {
    /// Remove the objective.
    Clear,
    /// Read or change its status.
    Control(SessionGoalControl),
    /// Open or save the native editor.
    Edit(Option<SessionGoalEdit>),
}

impl HeldGoal {
    /// Link a confirmed pause to the same native revision on replay. The two
    /// opaque components distinguish the native goal and its individual changes.
    pub(crate) fn pause_observation(&self) -> Option<GoalObservation> {
        if self.status != ThreadGoalStatus::Paused {
            return None;
        }
        let goal = serde_json::to_vec(&(
            crate::DESCRIPTOR.provider_id(),
            &self.thread_id,
            self.created_at,
        ))
        .expect("a native goal identity contains only strings and integers");
        let revision = serde_json::to_vec(&(
            self.updated_at,
            self.token_budget,
            self.tokens_used,
            self.time_used_seconds,
        ))
        .expect("a native goal revision contains only strings and integers");
        Some(GoalObservation::new(&goal, &revision))
    }
}

/// Verify the original destination against the settled slot before a goal write.
pub(super) fn matches_selection(
    leg: &RuntimeBinding,
    reading: &CodexSessionReading,
) -> Result<bool, CodexError> {
    Ok(
        leg.resume_handle.as_deref() == Some(reading.thread_id.as_str())
            && leg.spawn_config.provider_account_id == reading.provider_account_id
            && CodexConversationHome::checked(&leg.runtime_metadata).map_err(CodexError::Driver)?
                == CodexConversationHome::of_service(reading.service.home()),
    )
}

impl CodexDriver {
    /// A live lead must stay live. An independent agent owns its own queue while attached,
    /// and only its own stored thread while detached. Neither path opens a conversation.
    pub(crate) async fn pause_selected(
        &self,
        target: SessionGoalTarget,
        agent_id: AgentId,
        selected: &GoalConversation,
        start: Option<&StartAccount>,
    ) -> Result<DriverGoalResult, DriverError> {
        let session_id = target.session_id;
        let shared = self.parts()?;
        let (parts, leg) = match (target.independent_agent, selected) {
            (None, GoalConversation::Live(leg)) => (Arc::clone(shared), leg),
            (None, GoalConversation::Stored(leg)) => {
                shared.config_forks.join(session_id).await;
                let claim = shared.slots.claim_establishing(session_id).await?;
                if claim.live().is_some() {
                    return Err(no_live_session_refusal(session_id).into());
                }
                return shared.pause_stored(target, agent_id, leg, start).await;
            }
            (Some(agent), GoalConversation::Independent(leg)) if agent == agent_id => {
                // The session transition excludes a new agent opening. A closing route
                // still owns its thread until the service releases the registration.
                let Some((session, parts)) = self.agents.live(agent) else {
                    return shared.pause_stored(target, agent_id, leg, start).await;
                };
                if session != session_id {
                    return Err(no_live_session_refusal(session_id).into());
                }
                // A failed redial can leave the agent registered with an empty slot.
                // Only a vacancy under the slot's own transition permits a stored write.
                parts.config_forks.join(session_id).await;
                let claim = parts.slots.claim_establishing(session_id).await?;
                if claim.live().is_none() {
                    return parts.pause_stored(target, agent_id, leg, start).await;
                }
                drop(claim);
                (parts, leg)
            }
            (None, GoalConversation::Missing) => {
                return Ok(not_applied("Open the conversation first".to_owned()));
            }
            _ => return Err(no_live_session_refusal(session_id).into()),
        };
        Ok(parts
            .goals
            .control(
                target,
                Command::Control(SessionGoalControl::Pause),
                Some(leg),
            )
            .await?)
    }
}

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
}

impl CodexDriverParts {
    // Only the service may start. Use shared services without acquiring a different
    // agent's slot or relying on its live record.
    async fn pause_stored(
        &self,
        target: SessionGoalTarget,
        agent_id: AgentId,
        leg: &RuntimeBinding,
        start: Option<&StartAccount>,
    ) -> Result<DriverGoalResult, DriverError> {
        let session_id = target.session_id;
        if !self.goals.same_leg(target, leg).await? {
            return Ok(not_applied("Session settings changed".to_owned()));
        }
        let Some(thread_id) = leg.resume_handle.as_deref() else {
            return Err(no_live_session_refusal(session_id).into());
        };
        let account = &leg.spawn_config.provider_account_id;
        let Some(start) = start.filter(|start| &start.account == account) else {
            return Ok(not_applied("Session settings changed".to_owned()));
        };
        let home = CodexConversationHome::checked(&leg.runtime_metadata)?;
        let service = self
            .registry
            .session_service(session_id, account, home)
            .await?;
        let _thread = service.hold_dormant(thread_id)?;
        service
            .start_on(service.dependencies().startup_timeout, Some(start.clone()))
            .await?;
        let connection = service.connection()?;
        let _payer = service.hold_payer(account, &connection)?;
        let (_, _, folders, payment) = service.conversation_home_path(account, &connection).await?;
        let guards = [&payment];
        let requests = || {
            CodexRequests::selected(
                &connection,
                &guards,
                Some(&folders),
                Instant::now() + CODEX_REQUEST_TIMEOUT,
            )
        };
        if read_goal(requests(), thread_id).await?.is_none() {
            return Ok(not_applied("No goal set".to_owned()));
        }
        if !self.goals.same_leg(target, leg).await? {
            return Ok(not_applied("Session settings changed".to_owned()));
        }
        let receipt = StoredPause {
            session_id,
            agent_id,
            delivery: &self.delivery,
        };
        Ok(set_status(requests, thread_id, ThreadGoalStatus::Paused, Some(receipt)).await?)
    }
}

impl CodexSessionGoals {
    // A move or fork can update the original binding in place, including its payer.
    async fn same_leg(
        &self,
        target: SessionGoalTarget,
        selected: &RuntimeBinding,
    ) -> Result<bool, CodexError> {
        let current = self
            .engine
            .read_session_leg(
                target.session_id,
                crate::DESCRIPTOR.provider_id(),
                target.independent_agent,
            )
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?;
        Ok(current.as_ref() == Some(selected))
    }

    /// A command can only use the selected conversation.
    pub(super) async fn control(
        &self,
        target: SessionGoalTarget,
        control: Command,
        selected: Option<&RuntimeBinding>,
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
            if let Some(leg) = selected
                && !matches_selection(leg, &reading)?
            {
                return Ok(not_applied("Session settings changed".to_owned()));
            }
            let connection = reading.connection?;
            let _payer = reading
                .service
                .hold_payer(&reading.provider_account_id, &connection)?;
            let thread_id = reading.thread_id;
            if let Some(leg) = selected
                && !self.same_leg(target, leg).await?
            {
                return Ok(not_applied("Session settings changed".to_owned()));
            }
            let status = match control {
                Command::Clear => {
                    clear_goal(&connection, thread_id, ClearIntent::Remove(None)).await?;
                    return Ok(DriverGoalResult::Applied {});
                }
                Command::Control(SessionGoalControl::Read) => {
                    let goal = read_goal(&connection, &thread_id).await?;
                    return read_result(goal);
                }
                Command::Edit(edit) => {
                    return super::edit::Editor {
                        target,
                        service: &reading.service,
                        account: &reading.provider_account_id,
                        connection: &connection,
                        thread_id: &thread_id,
                        inbound: &inbound,
                        needs_repair: reading.needs_repair,
                    }
                    .run(edit)
                    .await;
                }
                Command::Control(SessionGoalControl::Pause) => ThreadGoalStatus::Paused,
                Command::Control(SessionGoalControl::Resume) => {
                    if !can_dispatch(&inbound, &connection, &thread_id, reading.needs_repair)
                        .await?
                    {
                        return Ok(not_applied("Session settings pending".to_owned()));
                    }
                    ThreadGoalStatus::Active
                }
            };
            set_status(|| (&connection).into(), &thread_id, status, None).await
        })
        .await
    }
}

/// Resuming and editing an active goal can both dispatch work on the original thread.
pub(super) async fn can_dispatch(
    inbound: &CodexSessionInboundSender,
    connection: &Arc<CodexAppServerConnection>,
    thread_id: &str,
    needs_repair: bool,
) -> Result<bool, CodexError> {
    require_goal_tools(connection, thread_id).await?;
    Ok(!needs_repair
        && matches!(
            prepare_goal(inbound, connection, thread_id, None, true).await?,
            CodexTurnAuthority::Ready
        ))
}

/// Explain a confirmed command refusal at the driver boundary, where a transport error
/// would lose this detail.
pub(super) fn goal_refused(reason: &'static str) -> CodexError {
    goal_failure(reason, std::io::Error::other(reason))
}

/// Explain a provider-side failure while keeping the original error for diagnosis.
pub(super) fn goal_failure(
    reason: &'static str,
    cause: impl std::error::Error + Send + Sync + 'static,
) -> CodexError {
    CodexError::Driver(
        actionable_refusal(
            &crate::DESCRIPTOR.provider_id(),
            reason,
            RefusalCode::ProviderUnavailable,
            cause,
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

impl HeldGoal {
    /// The status in a reply to a person's command.
    pub(super) fn status_label(&self) -> &'static str {
        match self.status {
            ThreadGoalStatus::Active => "Goal active",
            ThreadGoalStatus::Paused => words::GOAL_PAUSED_LABEL,
            ThreadGoalStatus::Blocked => words::GOAL_BLOCKED_LABEL,
            ThreadGoalStatus::BudgetLimited => words::GOAL_BUDGET_LABEL,
            ThreadGoalStatus::UsageLimited => words::GOAL_USAGE_LABEL,
            ThreadGoalStatus::Complete => words::GOAL_COMPLETED_LABEL,
        }
    }
}

/// Read the original thread's goal. Only an explicit null confirms its absence.
pub(super) async fn read_goal<'a>(
    connection: impl Into<CodexRequests<'a>>,
    thread_id: &str,
) -> Result<Option<HeldGoal>, CodexError> {
    let params = ThreadGoalGetParams {
        thread_id: thread_id.to_owned(),
    };
    let answer = connection
        .into()
        .request(THREAD_GOAL_GET_METHOD, &params)
        .await?;
    read_goal_answer(&answer, thread_id, THREAD_GOAL_GET_METHOD)
}

fn read_goal_answer(
    answer: &RawValue,
    thread_id: &str,
    method: &str,
) -> Result<Option<HeldGoal>, CodexError> {
    #[derive(Deserialize)]
    struct ThreadGoalAnswer {
        goal: serde_json::Value,
    }

    let unreadable = || unreadable_reply(method);
    let raw = read_codex_object::<ThreadGoalAnswer>(answer.get())
        .ok_or_else(unreadable)?
        .goal;
    if raw.is_null() {
        return Ok(None);
    }
    HeldGoal::read(&raw, thread_id)
        .map(Some)
        .ok_or_else(unreadable)
}

fn read_result(goal: Option<HeldGoal>) -> Result<DriverGoalResult, CodexError> {
    let text = goal.map_or_else(
        || "No goal set".to_owned(),
        |goal| format!("{} · {}", goal.status_label(), goal.objective.as_str()),
    );
    let output = FreeFormText::new(text).map_err(|error| {
        CodexError::transport_failure(unreadable_reply_detail(THREAD_GOAL_GET_METHOD), error)
    })?;
    Ok(DriverGoalResult::Read { output })
}

// A stored thread has no session queue to receive the provider's update.
struct StoredPause<'a> {
    session_id: SessionId,
    agent_id: AgentId,
    delivery: &'a CodexFrameDelivery,
}

async fn set_status<'a>(
    requests: impl Fn() -> CodexRequests<'a>,
    thread_id: &str,
    status: ThreadGoalStatus,
    receipt: Option<StoredPause<'_>>,
) -> Result<DriverGoalResult, CodexError> {
    let params = ThreadGoalSetParams {
        thread_id: thread_id.to_owned(),
        origin: ThreadGoalMutationOrigin::User,
        objective: None,
        token_budget: GoalBudget::Default,
        status,
    };
    let goal = match requests().request(THREAD_GOAL_SET_METHOD, &params).await {
        Ok(answer) => read_goal_answer(&answer, thread_id, THREAD_GOAL_SET_METHOD)
            .ok()
            .flatten(),
        Err(CodexError::Unanswered { .. }) => None,
        Err(error)
            if matches!(
                &error,
                CodexError::ProviderRequest { method, message, .. }
                    if method == THREAD_GOAL_SET_METHOD && message.ends_with(": no goal exists")
            ) =>
        {
            // A conditional write can miss because a different client replaced the goal.
            if read_goal(requests(), thread_id).await?.is_none() {
                return Ok(not_applied("No goal set".to_owned()));
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    // A lost receipt is safe to check, never to resend onto a possibly changed goal.
    let goal = match goal {
        Some(goal) => Some(goal),
        None => read_goal(requests(), thread_id).await?,
    };
    Ok(match goal {
        Some(goal) if goal.status == status => {
            if let Some(receipt) = receipt {
                let observation = goal.pause_observation();
                receipt
                    .delivery
                    .deliver_stored_pause(
                        receipt.session_id,
                        receipt.agent_id,
                        goal.objective,
                        observation,
                    )
                    .await?;
            }
            DriverGoalResult::Applied {}
        }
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
    let goal = read_goal_answer(answer, &params.thread_id, THREAD_GOAL_SET_METHOD).ok()??;
    matches_set(&goal, params).then_some(goal)
}

/// A null edit budget lets Codex apply its current policy. The service may
/// immediately stop a reopened goal if its existing usage exhausts that budget.
pub(super) fn matches_set(goal: &HeldGoal, params: &ThreadGoalSetParams) -> bool {
    let exhausted = matches!(params.token_budget, GoalBudget::Edit(_))
        && params.status == ThreadGoalStatus::Active
        && goal.status == ThreadGoalStatus::BudgetLimited
        && goal
            .token_budget
            .is_some_and(|budget| goal.tokens_used >= budget);
    Some(goal.objective.as_str()) == params.objective.as_deref()
        && (goal.status == params.status || exhausted)
        && params.token_budget.accepts(goal.token_budget)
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
    let (code, unanswered) = if let DriverError::Unanswered(error) = &failure {
        (error.refusal.code, true)
    } else if let DriverError::Refused(error) = &failure {
        (error.code, false)
    } else {
        (RefusalCode::ProviderUnavailable, false)
    };
    let recovery = paused.unwrap_or("Previous goal restored · Usage may have reset");
    let refusal = actionable_refusal(&crate::DESCRIPTOR.provider_id(), recovery, code, failure);
    CodexError::Driver(if unanswered {
        RequestUnanswered { refusal }.into()
    } else {
        refusal.into()
    })
}

/// An active put-back can dispatch. Preserve a previous objective and budget
/// paused only if the current thread cannot safely start a new turn.
pub(super) async fn held_goal_params(
    inbound: &CodexSessionInboundSender,
    connection: &Arc<CodexAppServerConnection>,
    thread_id: &str,
    goal: &HeldGoal,
) -> Result<(ThreadGoalSetParams, Option<&'static str>), CodexError> {
    let pause_reason = if matches!(goal.status, ThreadGoalStatus::Active) {
        match prepare_goal(inbound, connection, thread_id, None, true).await {
            Ok(CodexTurnAuthority::Ready) => None,
            Ok(CodexTurnAuthority::ForkOwed) => {
                Some("Previous goal paused · Usage may have reset · Session settings pending")
            }
            Err(CodexError::Driver(DriverError::Refused(refusal)))
                if refusal.code == RefusalCode::SessionPermissionLevelNotOffered =>
            {
                Some("Previous goal paused · Usage may have reset · Permission level unavailable")
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    Ok((
        ThreadGoalSetParams {
            thread_id: thread_id.to_owned(),
            origin: ThreadGoalMutationOrigin::User,
            objective: Some(goal.objective.as_str().to_owned()),
            status: if pause_reason.is_some() {
                ThreadGoalStatus::Paused
            } else {
                goal.status
            },
            token_budget: GoalBudget::Restore(goal.token_budget),
        },
        pause_reason,
    ))
}
