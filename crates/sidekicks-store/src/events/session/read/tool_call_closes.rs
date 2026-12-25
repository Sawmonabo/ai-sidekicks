//! The read of a run's tool calls whose result a transcript folds: a call the provider moved to
//! the background, and a call answered by more than one close.

use std::sync::LazyLock;

use rusqlite::named_params;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;

use super::{SessionEventReads, SessionLogReadError, payload_damage_of, readable_event_sql};
use crate::events::session::insert::TOOL_CALL_ID_PAYLOAD_KEY;
use crate::transcript::rejoin::row_condition_sql;

/// One result whose position the fold changes. A new invocation starts a new call even
/// when the provider reuses an id in the same run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallCloses {
    /// The sequence of a result or a stand-in.
    pub position: i64,
    /// The last close to place here, or none when this position disappears.
    pub replace_with: Option<i64>,
}

// Count openings separately within each id. The last close replaces the first one,
// superseding later closes and the backgrounded stand-in. A call still running keeps
// its stand-in. No result belonging to another opening participates in that decision.
static TOOL_CALL_CLOSES_SQL: LazyLock<String> = LazyLock::new(|| {
    let invoked = SessionEventType::AgentToolCallInvoked.as_str();
    let backgrounded = SessionEventType::AgentToolCallBackgrounded.as_str();
    let completed = SessionEventType::AgentToolCallCompleted.as_str();
    let failed = SessionEventType::AgentToolCallFailed.as_str();
    format!(
        "WITH calls AS (
           SELECT event.sequence, event.type,
                  json_extract(event.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}') AS call_id,
                  SUM(event.type = '{invoked}') OVER (
                    PARTITION BY json_extract(event.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}')
                    ORDER BY event.sequence) AS opening
             FROM session_events AS event
            WHERE event.session_id = @session_id AND event.run_id = @run_id
              AND event.type IN ('{invoked}', '{backgrounded}', '{completed}', '{failed}')
              AND {readable} AND {row}
         ), results AS (
           SELECT sequence,
                  MIN(CASE WHEN type <> '{backgrounded}' THEN sequence END) OVER call_rows AS first,
                  MAX(CASE WHEN type <> '{backgrounded}' THEN sequence END) OVER call_rows AS last
             FROM calls
            WHERE call_id IS NOT NULL AND type <> '{invoked}'
           WINDOW call_rows AS (PARTITION BY call_id, opening)
         )
         SELECT sequence, CASE WHEN sequence = first THEN last END
           FROM results
          WHERE first IS NOT NULL AND (sequence <> first OR first <> last)",
        readable = readable_event_sql("event"),
        row = row_condition_sql("event"),
    )
});

impl<DamagedFrom> SessionEventReads<'_, DamagedFrom>
where
    DamagedFrom: Fn(&SessionId) -> Option<i64>,
{
    /// The result positions the fold replaces or skips below the given bound.
    /// Reports the damaged event if SQLite cannot read its JSON.
    pub fn read_run_tool_call_closes(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
        before_sequence: Option<i64>,
    ) -> Result<Vec<ToolCallCloses>, SessionLogReadError> {
        let read_bound = self.read_bound(session_id, before_sequence);
        let read = || {
            self.reader
                .prepare_cached(&TOOL_CALL_CLOSES_SQL)?
                .query_map(
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@run_id": run_id.text().as_str(),
                        "@read_bound": read_bound,
                    },
                    |row| {
                        Ok(ToolCallCloses {
                            position: row.get(0)?,
                            replace_with: row.get(1)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()
        };
        read().map_err(|error| payload_damage_of(self.reader, session_id, error).into())
    }
}
