//! Classify a goal against this agent's last committed change. A native pause receipt,
//! notification and resumed snapshot can all report the same change.

use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::session::goal::{SessionGoalStatus, SessionGoalUpdatedPayload};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::run::delivery::GoalObservation;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::{
    SESSION_EVENTS_CORRELATION_INDEX, SESSION_EVENTS_TYPE_INDEX,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::appender::SessionEventDraft;

use super::errors::RunEngineError;
use super::{LIVE_APPEND_ATTEMPTS, RunEngine};

// An active update replaces any unfinished goal. A service can replay several
// pauses on registration. Find only the exact revision via the correlation index,
// then check the interval since that receipt for a different goal, status or clear.
// The first component of the observation identifies the goal through its revisions.
static PREVIOUS_GOAL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id FROM (
             SELECT id, type, json_extract(payload, '$.status') AS status
             FROM session_events
             WHERE @observation IS NULL AND session_id = @session AND type IN ('{update}', '{clear}')
               AND json_extract(payload, '$.agentId') = @agent
             ORDER BY sequence DESC LIMIT 1
         ) WHERE type = '{update}' AND status NOT IN ('complete','impossible')
         UNION ALL
         SELECT id FROM (
             SELECT id, sequence FROM session_events INDEXED BY {SESSION_EVENTS_CORRELATION_INDEX}
             WHERE correlation_id IS NOT NULL AND correlation_id = @observation
               AND session_id = @session AND type = '{update}'
               AND json_extract(payload, '$.agentId') = @agent
               AND json_extract(payload, '$.status') = 'paused'
               AND json_extract(payload, '$.goal.text') = @objective
             ORDER BY sequence DESC LIMIT 1
         ) AS receipt WHERE NOT EXISTS (
             SELECT 1 FROM session_events INDEXED BY {SESSION_EVENTS_TYPE_INDEX}
             WHERE session_id = @session AND sequence > receipt.sequence
               AND type IN ('{update}', '{clear}')
               AND json_extract(payload, '$.agentId') = @agent
               AND (type = '{clear}' OR json_extract(payload, '$.status') IS NOT 'paused'
                    OR json_extract(payload, '$.goal.text') IS NOT @objective
                    OR substr(correlation_id, 1, {prefix}) IS NOT substr(@observation, 1, {prefix}))
         )",
        prefix = GoalObservation::GOAL_PREFIX_LEN,
        update = SessionEventType::SessionGoalUpdated.as_str(),
        clear = SessionEventType::SessionGoalCleared.as_str(),
    )
});

impl RunEngine {
    /// Returns the written event id, reusing a confirmed pause reported again.
    pub(crate) async fn append_goal_update(
        &self,
        goal: SessionGoalUpdatedPayload,
        observation: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    ) -> Result<FreeFormText<EVENT_FIELD_MAX_LEN>, RunEngineError> {
        let session = goal.session_id;
        let agent = goal.agent_id;
        let observation = observation.filter(|_| goal.status == SessionGoalStatus::Paused);
        let mut event = SessionEvent::SessionGoalUpdated(goal);
        let mut attempts = LIVE_APPEND_ATTEMPTS;
        loop {
            let mut guards = Vec::new();
            if let SessionEvent::SessionGoalUpdated(change) = &mut event
                && (change.status == SessionGoalStatus::Active || observation.is_some())
            {
                let revision = observation.clone();
                let text = revision.as_ref().map(|_| change.goal.text.clone());
                let previous = self
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        let mut statement = reader.prepare_cached(&PREVIOUS_GOAL)?;
                        let found = statement
                            .query_row(
                                rusqlite::named_params! {
                                    "@session": session.text().as_str(),
                                    "@agent": agent.text().as_str(),
                                    "@observation": revision.as_ref().map(FreeFormText::as_str),
                                    "@objective": text.as_ref().map(FreeFormText::as_str),
                                },
                                |row| text_column(row, 0, FreeFormText::new),
                            )
                            .optional()?;
                        Ok::<_, RunEngineError>(found)
                    })
                    .await?;
                if observation.is_some()
                    && let Some(id) = previous
                {
                    return Ok(id);
                }
                change.replaced = previous.is_some();
                // A clear or another update can commit while this frame is being delivered.
                guards.push(WriteStatement {
                    sql: PREVIOUS_GOAL.as_str().into(),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@session", session.text().as_str()),
                        text_binding("@agent", agent.text().as_str()),
                        nullable_text_binding(
                            "@observation",
                            observation.as_ref().map(FreeFormText::as_str),
                        ),
                        nullable_text_binding(
                            "@objective",
                            observation.as_ref().map(|_| change.goal.text.as_str()),
                        ),
                    ]),
                    expected_row_count: Some(usize::from(change.replaced)),
                });
            }
            let mut draft = SessionEventDraft::of_session(session, &event)?;
            if let Some(revision) = &observation {
                draft.set_correlation_id(revision.clone());
            }
            attempts -= 1;
            let guarded = !guards.is_empty();
            match self.append(draft, guards, Vec::new(), None).await {
                Ok(receipt) => return Ok(receipt.id),
                Err(error)
                    if guarded && attempts > 0 && error.refused_statement_index() == Some(0) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}
