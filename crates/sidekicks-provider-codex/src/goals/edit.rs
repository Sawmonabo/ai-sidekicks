//! Editing keeps Codex's existing goal, budget and accumulated usage. A
//! provider reply or one same-thread read confirms the change. Never clear or replay.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::goal::{SessionGoal, SessionGoalEdit, SessionGoalEditResult};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::session_control::{DriverGoalResult, SessionGoalTarget};
use tokio::time::Instant;

use super::controls::{
    GoalBudget, ThreadGoalSetParams, can_dispatch, confirmed_goal, goal_refused, matches_set,
    read_goal,
};
use super::{HeldGoal, files, not_applied};
use crate::app_server_protocol::{
    THREAD_GOAL_SET_METHOD, ThreadGoalMutationOrigin, ThreadGoalStatus,
};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexRequests,
};

/// Borrowed only while the session queue, live slot and payer are held for one command.
pub(super) struct Editor<'a> {
    /// The lead or independent agent that addressed the original command.
    pub(super) target: SessionGoalTarget,
    /// The selected service and its native files.
    pub(super) service: &'a CodexService,
    /// The payer holding the conversation.
    pub(super) account: &'a ProviderAccountId,
    /// The connection that must answer for both the read and mutation.
    pub(super) connection: &'a Arc<CodexAppServerConnection>,
    /// The native thread claimed by the current slot.
    pub(super) thread_id: &'a str,
    /// The same session actor must authorize a possible dispatch.
    pub(super) inbound: &'a CodexSessionInboundSender,
    /// Pending settings prevent active goals from dispatching.
    pub(super) needs_repair: bool,
}

impl Editor<'_> {
    /// Reopen the provider's own selection at save time. Never keep a conversation
    /// or a lock open while the person writes.
    pub(super) async fn run(
        self,
        edit: Option<SessionGoalEdit>,
    ) -> Result<DriverGoalResult, CodexError> {
        let Some(current) = read_goal(self.connection, self.thread_id).await? else {
            return Ok(not_applied("No goal set".to_owned()));
        };
        let text = files::for_edit(
            self.service,
            self.account,
            self.connection,
            &current.objective,
        )
        .await?;
        let revision = self.revision(&current, text.as_ref())?;
        let Some(edit) = edit else {
            let summary = text.is_none().then(|| {
                FreeFormText::new("Couldn’t read the goal file · Editing its reference".to_owned())
                    .expect("a file read warning is nonblank")
            });
            let goal = SessionGoal {
                text: text.unwrap_or(current.objective),
            };
            return Ok(DriverGoalResult::Edit(SessionGoalEditResult::Draft {
                draft: SessionGoalEdit { goal, revision },
                summary,
            }));
        };
        if edit.revision != revision {
            return Ok(not_applied(
                "The goal changed · Open /goal edit again".to_owned(),
            ));
        }
        // Codex reopens terminal goals on edit. A paused or resumable stopped
        // goal stays stopped until the person resumes it.
        let status = match current.status {
            ThreadGoalStatus::BudgetLimited | ThreadGoalStatus::Complete => {
                ThreadGoalStatus::Active
            }
            ThreadGoalStatus::Active
            | ThreadGoalStatus::Paused
            | ThreadGoalStatus::Blocked
            | ThreadGoalStatus::UsageLimited => current.status,
        };
        if status == ThreadGoalStatus::Active
            && !can_dispatch(
                self.inbound,
                self.connection,
                self.thread_id,
                self.needs_repair,
            )
            .await?
        {
            return Ok(not_applied("Session settings pending".to_owned()));
        }
        let (objective, file) = files::prepare(
            self.service,
            self.account,
            self.connection,
            edit.goal.text.as_str(),
        )
        .await?;
        let params = ThreadGoalSetParams {
            thread_id: self.thread_id.to_owned(),
            origin: ThreadGoalMutationOrigin::User,
            objective: Some(objective),
            token_budget: GoalBudget::Edit(current.token_budget),
            status,
        };
        let (before, receipt) = match self.submit(&current, &params).await {
            Ok(result) => result,
            Err(error) => {
                if let Some(file) = file {
                    file.discard().await;
                }
                return Err(error);
            }
        };
        let confirmed = match receipt {
            Some(goal) => Some(goal),
            None => read_goal(self.connection, self.thread_id)
                .await?
                .filter(|goal| matches_set(goal, &params)),
        };
        let Some(goal) = confirmed.filter(|goal| {
            goal.created_at == before.created_at
                && goal.tokens_used >= before.tokens_used
                && goal.time_used_seconds >= before.time_used_seconds
        }) else {
            return Ok(not_applied(
                "Couldn’t confirm the edit · Check with /goal".to_owned(),
            ));
        };
        let used = goal.tokens_used;
        let (count, total) = match goal.token_budget {
            Some(limit) => (format!("{used} of {limit}"), limit),
            None => (used.to_string(), used),
        };
        let unit = if total == 1 { "token" } else { "tokens" };
        let elapsed = if goal.time_used_seconds > 0 {
            format!(" · {}s", goal.time_used_seconds)
        } else {
            String::new()
        };
        let summary = FreeFormText::new(format!(
            "{} · {count} {unit} used{elapsed}",
            goal.status_label()
        ))
        .expect("a status and token count form a nonblank summary");
        Ok(DriverGoalResult::Edit(SessionGoalEditResult::Saved {
            summary,
            draft: None,
        }))
    }

    // Work can continue while the editor is open. A change to the objective,
    // backing file, status or budget invalidates the edit. Usage alone does not.
    fn revision(
        &self,
        goal: &HeldGoal,
        text: Option<&FreeFormText<{ usize::MAX }>>,
    ) -> Result<Sha256Hex, CodexError> {
        let home = self
            .service
            .home()
            .codex_home
            .to_str()
            .ok_or_else(|| goal_refused("The Codex conversation folder is unavailable"))?;
        let revision = digest_canonical_json(&json!([
            self.target.session_id,
            self.target.independent_agent,
            self.account,
            home,
            goal.thread_id,
            goal.created_at,
            goal.status,
            goal.token_budget.map(|value| value.to_string()),
            goal.objective,
            text,
        ]))
        .expect("an edit selection contains only native identifiers, numbers and text");
        Ok(revision)
    }

    // This service exposes no conditional goal id. Recheck the goal after file
    // preparation and authorization, immediately before the only mutation.
    async fn submit(
        &self,
        current: &HeldGoal,
        params: &ThreadGoalSetParams,
    ) -> Result<(HeldGoal, Option<HeldGoal>), CodexError> {
        let (_, _, folders, payment) = self
            .service
            .conversation_home_path(self.account, self.connection)
            .await?;
        let guards = [&payment];
        let requests = || {
            CodexRequests::selected(
                self.connection,
                &guards,
                Some(&folders),
                Instant::now() + CODEX_REQUEST_TIMEOUT,
            )
        };
        let changed = || goal_refused("The goal changed · Open /goal edit again");
        let latest = read_goal(requests(), self.thread_id)
            .await?
            .ok_or_else(changed)?;
        if latest.status != current.status
            || latest.token_budget != current.token_budget
            || latest.created_at != current.created_at
            || latest.objective != current.objective
            || latest.tokens_used < current.tokens_used
            || latest.time_used_seconds < current.time_used_seconds
        {
            return Err(changed());
        }
        match requests().request(THREAD_GOAL_SET_METHOD, params).await {
            Ok(answer) => Ok((latest, confirmed_goal(params, &answer))),
            Err(CodexError::Unanswered { .. }) => Ok((latest, None)),
            Err(error) => Err(error),
        }
    }
}
