//! Codex's reports of a change to the goal of the session's own conversation, the daemon's own set
//! and clear among them, as the goal row of the session's lead agent: an update draws the goal at
//! its status, a clear draws the clear, except while the driver changes the goal, whose clear and
//! interim updates fold into the row of the goal the change answered, drawn only once Codex took
//! it. A helper's goal draws no row until the agent tree names helpers; it and a report this
//! reader cannot place are logged and dropped.

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::session::goal::{
    SessionGoal, SessionGoalClearedPayload, SessionGoalStatus, SessionGoalUpdatedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{GoalObservation, InboundDelivery, SessionScopedRow};

use crate::app_server_protocol::{THREAD_GOAL_CLEARED_METHOD, ThreadGoalStatus};
use crate::delivery::frames::CodexFrameDelivery;
use crate::goals::HeldGoal;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::transport::diagnostics::{CodexGoalDropReason, CodexTransportDiagnostic};

impl CodexFrameDelivery {
    /// A dormant thread has no frame queue. Write its confirmed pause through
    /// the same event owner while the command still holds its original binding.
    pub(crate) async fn deliver_stored_pause(
        &self,
        session: SessionId,
        agent: AgentId,
        text: FreeFormText<{ usize::MAX }>,
        observation: Option<GoalObservation>,
    ) -> Result<(), CodexError> {
        let row = goal_update(session, agent, text, ThreadGoalStatus::Paused, observation);
        self.dependencies
            .dispatch
            .dispatch(InboundDelivery::SessionEvent { row })
            .await
            .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?;
        Ok(())
    }

    /// Appends the goal row a `thread/goal/updated` or `thread/goal/cleared` frame draws.
    pub(super) async fn deliver_goal(
        &self,
        record: &CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
    ) {
        let thread_id = read_non_empty_string(members, "threadId");
        let run_routes = &self.dependencies.run_routes;
        let is_own_thread = thread_id == Some(record.thread_id.as_str());
        let is_cleared = method == THREAD_GOAL_CLEARED_METHOD;
        if is_own_thread && let Some(replace) = run_routes.goal_replace(record.session_id) {
            // The replace's clear and its updates before the awaited one: the awaited goal's row
            // stands for them all.
            if is_cleared {
                return;
            }
            let awaited = members
                .get("goal")
                .and_then(|goal| HeldGoal::read(goal, &record.thread_id))
                .and_then(|goal| run_routes.settle_awaited_goal_update(record.session_id, &goal));
            match awaited {
                Some(true) => {}
                Some(false) => return,
                None => {
                    if read_goal_objective(members).is_some_and(|objective| {
                        replace
                            .absorbed_objectives
                            .iter()
                            .any(|absorbed| absorbed == objective)
                    }) {
                        return;
                    }
                }
            }
        }
        let row = if !is_own_thread {
            Err(CodexGoalDropReason::OtherThread)
        } else if is_cleared {
            Ok(SessionScopedRow::GoalCleared(SessionGoalClearedPayload {
                session_id: record.session_id,
                agent_id: record.lead_agent_id,
            }))
        } else {
            read_goal_update(record, members)
        };
        match row {
            Ok(row) => {
                self.send(record, InboundDelivery::SessionEvent { row }, method)
                    .await;
            }
            Err(reason) => CodexTransportDiagnostic::GoalNotificationDropped {
                method: method.to_owned(),
                session_id: record.session_id,
                thread_id: thread_id.map(str::to_owned),
                reason,
            }
            .report(),
        }
    }
}

// The objective of a `thread/goal/updated` frame's goal.
fn read_goal_objective(members: &Map<String, Value>) -> Option<&str> {
    members
        .get("goal")
        .and_then(Value::as_object)
        .and_then(|goal| read_non_empty_string(goal, "objective"))
}

// The lead's goal at the status a `thread/goal/updated` frame's goal names. Codex's goal carries
// no reason, and Codex never rules a goal impossible.
fn read_goal_update(
    record: &CodexSessionRecord,
    members: &Map<String, Value>,
) -> Result<SessionScopedRow, CodexGoalDropReason> {
    let goal = members.get("goal").and_then(Value::as_object);
    let text = read_goal_objective(members)
        .and_then(|objective| FreeFormText::new(objective.to_owned()).ok())
        .ok_or(CodexGoalDropReason::NoObjective)?;
    let status = goal
        .and_then(|goal| read_non_empty_string(goal, "status"))
        .and_then(|status| status.parse::<ThreadGoalStatus>().ok())
        .ok_or(CodexGoalDropReason::UnknownStatus)?;
    let observation = if status == ThreadGoalStatus::Paused {
        let raw = members
            .get("goal")
            .ok_or(CodexGoalDropReason::NoObjective)?;
        HeldGoal::read(raw, &record.thread_id)
            .ok_or(CodexGoalDropReason::OtherThread)?
            .pause_observation()
    } else {
        None
    };
    Ok(goal_update(
        record.session_id,
        record.lead_agent_id,
        text,
        status,
        observation,
    ))
}

fn goal_update(
    session_id: SessionId,
    agent_id: AgentId,
    text: FreeFormText<{ usize::MAX }>,
    status: ThreadGoalStatus,
    observation: Option<GoalObservation>,
) -> SessionScopedRow {
    let payload = SessionGoalUpdatedPayload {
        session_id,
        agent_id,
        goal: SessionGoal { text },
        status: session_goal_status(status),
        replaced: false,
        reason: None,
    };
    SessionScopedRow::GoalUpdated {
        payload,
        observation,
    }
}

fn session_goal_status(status: ThreadGoalStatus) -> SessionGoalStatus {
    match status {
        ThreadGoalStatus::Active => SessionGoalStatus::Active,
        ThreadGoalStatus::Paused => SessionGoalStatus::Paused,
        ThreadGoalStatus::Blocked => SessionGoalStatus::Blocked,
        ThreadGoalStatus::UsageLimited => SessionGoalStatus::UsageLimited,
        ThreadGoalStatus::BudgetLimited => SessionGoalStatus::BudgetLimited,
        ThreadGoalStatus::Complete => SessionGoalStatus::Complete,
    }
}
