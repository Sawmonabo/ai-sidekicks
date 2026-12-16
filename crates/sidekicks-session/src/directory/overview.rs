//! The terminal pane's compact view of the sessions, agents and runs projections.

use rusqlite::Connection;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::directory::{
    SessionActivity, SessionOverviewAgent, SessionOverviewSession,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;

use super::run_activity::session_activity_sql;
use crate::plan_holds::PlanHolds;
use crate::run::agent::queued_run_agent_sql;

/// The statement the pane keeps in each read connection's statement cache.
pub const SESSION_OVERVIEW_STATEMENT_CAPACITY: usize = 1;

/// A single SQLite snapshot, using the list's activity rule and the agents' join order.
pub struct SessionOverviewQuery(String);

impl SessionOverviewQuery {
    /// Builds the statement once, including the plan holds that wait without a running turn.
    pub fn new(plan_holds: &dyn PlanHolds) -> Self {
        let activity = session_activity_sql(
            "s.id",
            "s.last_run_outcome",
            &plan_holds.waiting_plan_sql("s.id"),
        );
        let queued = SessionEventType::AgentRunQueued.as_str();
        let agent = queued_run_agent_sql("queued");
        let readable = outside_skipped_ranges_sql("queued");
        let purging = <&str>::from(SessionState::PurgeRequested);
        Self(format!(
            "SELECT s.id, COALESCE(s.name, s.first_message_preview), {activity},
                    a.name, a.provider_name,
                    (SELECT runs.state
                       FROM session_events AS queued JOIN runs ON runs.run_id = queued.run_id AND runs.session_id = s.id
                      WHERE queued.session_id = s.id AND queued.type = '{queued}'
                        AND {readable} AND json_valid(queued.payload) AND {agent} = a.id
                      ORDER BY queued.sequence DESC LIMIT 1)
               FROM sessions AS s JOIN agents AS a ON a.session_id = s.id
              WHERE s.state <> '{purging}'
              ORDER BY s.rowid, a.created_at, a.rowid"
        ))
    }

    /// Reads the pane in session order. The first agent to join each session is its lead.
    pub fn read(&self, reader: &Connection) -> rusqlite::Result<Vec<SessionOverviewSession>> {
        let mut sessions: Vec<SessionOverviewSession> = Vec::new();
        let mut statement = reader.prepare_cached(&self.0)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id = text_column(row, 0, |text| SessionId::new(&text))?;
            let provider = text_column(row, 4, closed_word::<ProviderId>)?;
            if sessions.last().is_none_or(|session| session.id != id) {
                sessions.push(SessionOverviewSession {
                    id,
                    title: optional_text_column(row, 1, FreeFormText::new)?,
                    provider: provider.clone(),
                    state: text_column(row, 2, closed_word)?,
                    agents: Vec::new(),
                });
            }
            let session = sessions.last_mut().expect("this row opened its session");
            let state = match optional_text_column(row, 5, closed_word::<RunState>)? {
                Some(RunState::WaitingForInput | RunState::WaitingForApproval) => {
                    SessionActivity::Waiting
                }
                Some(RunState::Running | RunState::Starting | RunState::Pausing) => {
                    SessionActivity::Running
                }
                Some(RunState::Completed) => SessionActivity::Done,
                Some(RunState::Failed) => SessionActivity::Failed,
                None
                | Some(
                    RunState::Queued | RunState::Interrupted | RunState::Paused | RunState::Stopped,
                ) => SessionActivity::Idle,
            };
            session.agents.push(SessionOverviewAgent {
                name: text_column(row, 3, FreeFormText::new)?,
                provider,
                state,
            });
        }
        Ok(sessions)
    }
}
