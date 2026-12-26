//! The tool calls a session's log still holds in the background: those a provider moved there with
//! no close since, and those whose last close is the daemon's settle naming why the call ended with
//! no result, so a later ending of theirs still lands; and the sessions that hold an open one. The
//! driver reads a session's held calls through [`StoredHeldToolCalls`].

use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::declared_variants::{
    ToolActivityPayload, ToolCallBackgroundedPayload, ToolCallEndCause,
};
use sidekicks_contracts::event::envelope::{EventOccurredAt, SOURCE_EPOCH_PAYLOAD_KEY};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_provider::port::held_tool_calls::{
    HELD_TOOL_CALLS_READ_MAX, HeldToolCall, HeldToolCallReads,
};
use sidekicks_provider::runtime_binding::store::StoredBindingIdInvalid;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, optional_text_column, text_column,
};
use sidekicks_store::events::session::insert::TOOL_CALL_ID_PAYLOAD_KEY;
use sidekicks_store::events::session::read::readable_event_sql;

use crate::run::read::{NEAREST_LINEAGE_BINDING_ORDER_SQL, provider_lineage_sql};

// The payload member that names why a call ended with no result.
const END_CAUSE_PAYLOAD_KEY: &str = "endCause";

/// The statements a read connection keeps prepared for the held calls of one session; the sessions
/// that hold one are read at the start, whose set counts that statement.
pub const HELD_TOOL_CALLS_STATEMENT_CAPACITY: usize = 1;

// An unstamped after-run row may join a stamped opening, but two stamped rows must agree.
fn same_call_sql(row: &str) -> String {
    format!(
        "{row}.session_id = held.session_id
        AND {row}.run_id = held.run_id
        AND json_extract({row}.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}')
          = json_extract(held.payload, '$.{TOOL_CALL_ID_PAYLOAD_KEY}')
        AND (json_extract({row}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}') IS NULL
          OR json_extract(held.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}') IS NULL
          OR json_extract({row}.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}')
            = json_extract(held.payload, '$.{SOURCE_EPOCH_PAYLOAD_KEY}'))"
    )
}

// A task owns its own ending, even after the provider reuses the call id. An unnamed close
// only pairs when no later invocation or competing task could account for it.
fn closes_held_call_sql() -> String {
    format!(
        "close.type IN ('{completed}', '{failed}')
        AND close.sequence > held.sequence
        AND {same_call}
        AND (json_extract(close.payload, '$.taskId') = json_extract(held.payload, '$.taskId')
          OR (json_extract(close.payload, '$.taskId') IS NULL
            AND NOT EXISTS (
              SELECT 1 FROM session_events AS other
              WHERE other.type IN ('{invoked}', '{backgrounded}')
                AND other.sequence < close.sequence
                AND {same_id}
                AND ((other.type = '{invoked}' AND other.sequence > held.sequence)
                  OR (other.type = '{backgrounded}'
                    AND json_extract(other.payload, '$.taskId')
                      <> json_extract(held.payload, '$.taskId'))))))",
        same_call = same_call_sql("close"),
        same_id = same_call_sql("other"),
        invoked = SessionEventType::AgentToolCallInvoked.as_str(),
        backgrounded = SessionEventType::AgentToolCallBackgrounded.as_str(),
        completed = SessionEventType::AgentToolCallCompleted.as_str(),
        failed = SessionEventType::AgentToolCallFailed.as_str(),
    )
}

/// Locates the latest readable end of a task so its owner can retrieve the result after delivery.
pub fn read_task_end(
    reader: &Connection,
    session: SessionId,
    task: &str,
    read_bound: i64,
) -> rusqlite::Result<Option<(RunId, i64)>> {
    static END: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT held.run_id, close.sequence FROM session_events AS held
         JOIN session_events AS close ON {closing}
         WHERE held.session_id=@session AND held.type='{backgrounded}'
           AND json_extract(held.payload, '$.taskId')=@task
           AND {readable_held} AND {readable_close}
         ORDER BY close.sequence DESC LIMIT 1",
            closing = closes_held_call_sql(),
            backgrounded = SessionEventType::AgentToolCallBackgrounded.as_str(),
            readable_held = readable_event_sql("held"),
            readable_close = readable_event_sql("close"),
        )
    });
    reader
        .prepare(&END)?
        .query_row(
            named_params! {
                "@session": session.text().as_str(),
                "@task": task,
                "@read_bound": read_bound,
            },
            |row| Ok((text_column(row, 0, |text| RunId::new(&text))?, row.get(1)?)),
        )
        .optional()
}

// Each background row of the session with its call's last close, kept while there is none or it
// is a `failed` row naming why the call ended with no result, and, when `@opened_after` is set,
// while its call's opening (else the background row itself, when no opening reads) is past that
// sequence, newest first: its payload, its call's latest opening's stored time before it, the
// close's `endCause`, the binding for its close and the opening payload, read once by its
// sequence. That binding is the nearest run's up the provider subagent lineage that has one, that
// run's newest by when each was recorded and then by id, so a helper's call answers its lead's
// binding, which its process runs on; a run with none anywhere up its lineage reads NULL, which
// fails the read. `background` is read twice, so SQLite keeps it once. The type is written as a
// literal so the planner can match the background index.
static SELECT_HELD_TOOL_CALLS_SQL: LazyLock<String> = LazyLock::new(|| {
    let failed = SessionEventType::AgentToolCallFailed.as_str();
    format!(
        "WITH RECURSIVE background AS (
  SELECT held.sequence, held.run_id, held.payload,
    (SELECT close.sequence FROM session_events AS close
      WHERE {closes_held_call}
      ORDER BY close.sequence DESC
      LIMIT 1) AS close_sequence,
    (SELECT invoked.sequence FROM session_events AS invoked
      WHERE invoked.type = '{invoked}'
        AND invoked.sequence < held.sequence
        AND {same_opening}
      ORDER BY invoked.sequence DESC
      LIMIT 1) AS opening_sequence
  FROM session_events AS held
  WHERE held.session_id = @session_id
    AND held.type = '{backgrounded}'
    AND (@task IS NULL OR json_extract(held.payload, '$.taskId') = @task)
),
{lineage}
SELECT background.payload,
  opening.occurred_at,
  json_extract(close.payload, '$.{END_CAUSE_PAYLOAD_KEY}'),
  (SELECT binding.id FROM lineage
    JOIN runtime_bindings AS binding ON binding.run_id = lineage.run_id
    WHERE lineage.origin_run_id = background.run_id
    {NEAREST_LINEAGE_BINDING_ORDER_SQL}),
  opening.payload
FROM background
LEFT JOIN session_events AS opening
  ON opening.session_id = @session_id AND opening.sequence = background.opening_sequence
LEFT JOIN session_events AS close
  ON close.session_id = @session_id AND close.sequence = background.close_sequence
WHERE (close.sequence IS NULL
    OR (close.type = '{failed}'
      AND json_extract(close.payload, '$.{END_CAUSE_PAYLOAD_KEY}') IS NOT NULL))
  AND (@opened_after IS NULL
    OR COALESCE(background.opening_sequence, background.sequence) > @opened_after)
ORDER BY background.sequence DESC
LIMIT {HELD_TOOL_CALLS_READ_MAX}",
        closes_held_call = closes_held_call_sql(),
        same_opening = same_call_sql("invoked"),
        backgrounded = SessionEventType::AgentToolCallBackgrounded.as_str(),
        invoked = SessionEventType::AgentToolCallInvoked.as_str(),
        lineage =
            provider_lineage_sql("SELECT DISTINCT background.run_id AS run_id FROM background"),
    )
});

// Every session with a background row and no close of its call after it, and whether the session
// is closed. The type is written as a literal so the planner can match the background index.
static SELECT_SESSIONS_HOLDING_TOOL_CALLS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT held.session_id,
    EXISTS (SELECT 1 FROM sessions
      WHERE sessions.id = held.session_id AND sessions.state = '{closed}')
  FROM session_events AS held
  WHERE held.type = '{backgrounded}'
    AND NOT EXISTS (SELECT 1 FROM session_events AS close WHERE {closes_held_call})
  ORDER BY held.session_id",
        closed = <&'static str>::from(SessionState::Closed),
        backgrounded = SessionEventType::AgentToolCallBackgrounded.as_str(),
        closes_held_call = closes_held_call_sql(),
    )
});

/// `session_id`'s held calls read on `reader`, newest first and at most
/// [`HELD_TOOL_CALLS_READ_MAX`]: each call moved to the background with no close after it, and
/// each whose last close is a `failed` row naming why it ended with no result, each with the
/// binding its close is appended on: the newest of the nearest run up its provider subagent
/// lineage that has one. With `opened_after`, only the calls whose opening sits past that
/// sequence, or whose background row does where no opening reads. Fails when SQLite refuses the
/// read, a background or opening payload, time, end cause or binding id does not read as its
/// type, or no run up the call's lineage has a binding.
pub fn read_held_tool_calls(
    reader: &Connection,
    session_id: &SessionId,
    opened_after: Option<i64>,
) -> rusqlite::Result<Vec<HeldToolCall>> {
    held_calls(reader, session_id, opened_after, None)
}

/// Reads one task by its durable handle even if many newer calls have started in the session.
pub fn read_held_task(
    reader: &Connection,
    session_id: &SessionId,
    task: &str,
) -> rusqlite::Result<Option<HeldToolCall>> {
    Ok(held_calls(reader, session_id, None, Some(task))?
        .into_iter()
        .next())
}

fn held_calls(
    reader: &Connection,
    session_id: &SessionId,
    opened_after: Option<i64>,
    task: Option<&str>,
) -> rusqlite::Result<Vec<HeldToolCall>> {
    reader
        .prepare_cached(&SELECT_HELD_TOOL_CALLS_SQL)?
        .query_map(
            named_params! {
                "@session_id": session_id.text().as_str(),
                "@opened_after": opened_after,
                "@task": task,
            },
            |row| {
                let held = text_column(row, 0, |text| {
                    serde_json::from_str::<ToolCallBackgroundedPayload>(&text)
                        .map_err(StoredJsonFault::from)
                })?;
                let opening = optional_text_column(row, 4, |text| {
                    serde_json::from_str::<ToolActivityPayload>(&text)
                        .map_err(StoredJsonFault::from)
                })?;
                Ok(HeldToolCall::from_backgrounded(
                    &held,
                    text_column(row, 3, |text| {
                        RuntimeBindingId::new(text).ok_or(StoredBindingIdInvalid)
                    })?,
                    opening,
                    optional_text_column(row, 1, EventOccurredAt::new)?,
                    optional_text_column(row, 2, closed_word::<ToolCallEndCause>)?,
                ))
            },
        )?
        .collect()
}

/// The session logs' held calls, each read through the daemon's read pool.
pub struct StoredHeldToolCalls {
    pool: Arc<DatabaseReadPool>,
}

impl StoredHeldToolCalls {
    /// The held calls read through `pool`.
    pub fn new(pool: Arc<DatabaseReadPool>) -> Self {
        Self { pool }
    }
}

impl HeldToolCallReads for StoredHeldToolCalls {
    fn read_held_tool_calls(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Vec<HeldToolCall>, Box<dyn Error + Send + Sync>>> {
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok(read_held_tool_calls(reader, &session_id, None)?)
            })
            .boxed()
    }
}

/// A session holding a call moved to the background with no close after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionHoldingToolCalls {
    /// The session.
    pub session_id: SessionId,
    /// Whether the session itself closed, so no resume of it settles the call.
    pub is_closed: bool,
}

/// Every session that holds a call moved to the background with no close after it, read on
/// `reader`, uncapped. Fails when SQLite refuses the read or a stored session id is not one.
pub fn read_sessions_holding_tool_calls(
    reader: &Connection,
) -> rusqlite::Result<Vec<SessionHoldingToolCalls>> {
    reader
        .prepare_cached(&SELECT_SESSIONS_HOLDING_TOOL_CALLS_SQL)?
        .query_map([], |row| {
            Ok(SessionHoldingToolCalls {
                session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                is_closed: row.get(1)?,
            })
        })?
        .collect()
}
