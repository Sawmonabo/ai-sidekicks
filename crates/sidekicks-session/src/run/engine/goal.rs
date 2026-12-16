//! Classify a provider's active goal against this agent's committed history, including rows
//! outside the window loaded by the desktop. A clear or a terminal result ends the goal.

use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::session::goal::{SessionGoalStatus, SessionGoalUpdatedPayload};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::log_service::EventLogAppendReceipt;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::errors::RunEngineError;
use super::{LIVE_APPEND_ATTEMPTS, RunEngine};

static ACTIVE_GOAL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM (
             SELECT type, json_extract(payload, '$.status') AS status
             FROM session_events
             WHERE session_id = @session AND type IN ('{update}', '{clear}')
               AND json_extract(payload, '$.agentId') = @agent
             ORDER BY sequence DESC LIMIT 1
         ) WHERE type = '{update}' AND status NOT IN ('complete','impossible')",
        update = SessionEventType::SessionGoalUpdated.as_str(),
        clear = SessionEventType::SessionGoalCleared.as_str(),
    )
});

impl RunEngine {
    /// Writes the provider update with the label determined by the immediately preceding goal.
    pub(crate) async fn append_goal_update(
        &self,
        goal: SessionGoalUpdatedPayload,
    ) -> Result<EventLogAppendReceipt, RunEngineError> {
        let session = goal.session_id;
        let agent = goal.agent_id;
        let mut event = SessionEvent::SessionGoalUpdated(goal);
        let mut attempts = LIVE_APPEND_ATTEMPTS;
        loop {
            let mut guards = Vec::new();
            if let SessionEvent::SessionGoalUpdated(change) = &mut event
                && change.status == SessionGoalStatus::Active
            {
                change.replaced = self
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        let mut statement = reader.prepare_cached(&ACTIVE_GOAL)?;
                        let found = statement
                            .query_row(
                                rusqlite::named_params! {
                                    "@session": session.text().as_str(),
                                    "@agent": agent.text().as_str(),
                                },
                                |_| Ok(()),
                            )
                            .optional()?;
                        Ok::<_, RunEngineError>(found.is_some())
                    })
                    .await?;
                // A clear or another update can commit while this frame is being delivered.
                guards.push(WriteStatement {
                    sql: ACTIVE_GOAL.as_str().into(),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@session", session.text().as_str()),
                        text_binding("@agent", agent.text().as_str()),
                    ]),
                    expected_row_count: Some(usize::from(change.replaced)),
                });
            }
            let draft = SessionEventDraft::of_session(session, &event)?;
            attempts -= 1;
            let guarded = !guards.is_empty();
            match self.append(draft, guards, Vec::new(), None).await {
                Ok(receipt) => return Ok(receipt),
                Err(error)
                    if guarded && attempts > 0 && error.refused_statement_index() == Some(0) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}
