//! Native goal snapshots and the one-turn continuation deferral that Codex
//! writes alongside a fork. Inspect both under the same database snapshot.

use std::io;

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sidekicks_provider::driver::error_causes::active_goal_refusal;
use sidekicks_std::file::run_on_blocking_thread;

use super::{HeldGoal, ResumeGoals, ThreadGoalStatus, check_goal_before_resume, files};
use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::service::{sqlite, supervisor::CodexService};
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

/// The exact row inherited by a Codex fork, including its millisecond clocks.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Goal {
    #[serde(rename = "goal_id")]
    id: String,
    /// Native short objective or service-local long objective reference.
    pub(crate) objective: String,
    status: String,
    token_budget: Option<i64>,
    tokens_used: i64,
    time_used_seconds: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl Goal {
    /// Select one materialized goal, refusing malformed or oversized columns.
    pub(crate) fn read(db: &Connection, thread_id: &str) -> io::Result<Option<Self>> {
        db.query_row(
            "SELECT CASE WHEN length(CAST(goal_id AS BLOB)) <= 512 THEN goal_id END,
             CASE WHEN length(CAST(objective AS BLOB)) <= ? THEN objective END,
             CASE WHEN length(CAST(status AS BLOB)) <= 32 THEN status END,
             token_budget, tokens_used, time_used_seconds, created_at_ms, updated_at_ms
             FROM thread_goals WHERE thread_id = ?",
            params![files::OBJECTIVE_LIMIT * 4, thread_id],
            |row| {
                Ok(Self {
                    id: row.get(0)?,
                    objective: row.get(1)?,
                    status: row.get(2)?,
                    token_budget: row.get(3)?,
                    tokens_used: row.get(4)?,
                    time_used_seconds: row.get(5)?,
                    created_at_ms: row.get(6)?,
                    updated_at_ms: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(io::Error::other)
    }

    /// Project a stored goal into the form returned by the native read endpoint.
    pub(crate) fn projected(&self, thread_id: &str) -> io::Result<HeldGoal> {
        for timestamp in [self.created_at_ms, self.updated_at_ms] {
            jiff::Timestamp::from_millisecond(timestamp).map_err(io::Error::other)?;
        }
        if self.id.is_empty()
            || self.id.len() > 512
            || self.objective.trim().is_empty()
            || self.objective.chars().count() > files::OBJECTIVE_LIMIT
        {
            return Err(invalid());
        }
        let status = match self.status.as_str() {
            "usage_limited" => "usageLimited",
            "budget_limited" => "budgetLimited",
            status @ ("active" | "paused" | "blocked" | "complete") => status,
            _ => return Err(invalid()),
        };
        HeldGoal::read(
            &json!({
                "threadId": thread_id, "objective": self.objective, "status": status,
                "tokenBudget": self.token_budget, "tokensUsed": self.tokens_used,
                "timeUsedSeconds": self.time_used_seconds,
                "createdAt": self.created_at_ms.div_euclid(1000),
                "updatedAt": self.updated_at_ms.div_euclid(1000),
            }),
            thread_id,
        )
        .ok_or_else(invalid)
    }

    /// Insert a new snapshot with a deferral in the caller's native transaction.
    pub(crate) fn insert(&self, db: &Connection, thread_id: &str) -> io::Result<()> {
        self.projected(thread_id)?;
        db.execute(
            "INSERT INTO thread_goals (thread_id, goal_id, objective, status, token_budget,
             tokens_used, time_used_seconds, created_at_ms, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                thread_id,
                self.id,
                self.objective,
                self.status,
                self.token_budget,
                self.tokens_used,
                self.time_used_seconds,
                self.created_at_ms,
                self.updated_at_ms
            ],
        )
        .map_err(io::Error::other)?;
        db.execute(
            "INSERT INTO thread_goal_continuation_deferrals (thread_id) VALUES (?)",
            [thread_id],
        )
        .map_err(io::Error::other)?;
        Ok(())
    }
}

/// True only until the native goal runtime consumes this thread's deferral.
pub(crate) fn deferred(db: &Connection, id: &str) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_goal_continuation_deferrals WHERE thread_id=?)",
        [id],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}

pub(super) async fn protected(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    goal: HeldGoal,
) -> Result<bool, CodexError> {
    verify_resume(service, connection, goal.thread_id.clone(), Some(goal)).await
}

/// Refuse an unprotected active goal even when the service disables goal
/// reads. Parent-owned children ignore overrides and inherit their settings.
pub(crate) async fn check_inherited(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    id: &str,
) -> Result<(), CodexError> {
    if let ResumeGoals::Disabled = check_goal_before_resume(service, connection, id).await?
        && !verify_resume(service, connection, id.to_owned(), None).await?
    {
        return Err(CodexError::Driver(active_goal_refusal(&DESCRIPTOR)));
    }
    Ok(())
}

async fn verify_resume(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    id: String,
    expected: Option<HeldGoal>,
) -> Result<bool, CodexError> {
    let launch = sqlite::bound(service, connection).map_err(CodexError::Driver)?;
    let verified = run_on_blocking_thread(move || {
        launch.goals(false, |db| {
            let transaction = db.transaction().map_err(io::Error::other)?;
            let stored = Goal::read(&transaction, &id)?
                .map(|current| current.projected(&id))
                .transpose()?;
            if expected.is_some() && stored != expected {
                return Ok(false);
            }
            Ok(
                stored.is_none_or(|goal| goal.status != ThreadGoalStatus::Active)
                    || deferred(&transaction, &id)?,
            )
        })
    })
    .await
    .map_err(|error| CodexError::Driver(internal(error)))?;
    Ok(verified && service.is_current_connection(connection))
}
