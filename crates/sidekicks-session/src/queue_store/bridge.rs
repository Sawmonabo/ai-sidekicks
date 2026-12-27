//! Ownership of a direct conversation travels with the admission of its first run.
//! An idle conversation keeps the handle until an explicit close or session end.

use std::borrow::Cow;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queued::AgentRunQueuedPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::sql_list::sql_list_of_every;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use strum::{EnumString, IntoStaticStr, VariantArray};

use super::NewQueueItem;

/// Why an open handle was released. Interrupting a turn leaves the conversation open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumString, IntoStaticStr, VariantArray)]
#[strum(serialize_all = "camelCase")]
pub enum BridgeHandleCloseReason {
    /// The caller asked to close this particular conversation.
    CallerClosed,
    /// The session ended, releasing all its remaining conversations.
    SessionEnded,
}

// The writer takes the number and pre-admission cursor before the queued events in this
// same transaction. A follow-up on the handle uses the existing conversation.
const MINT_HANDLE_SQL: &str = "
  INSERT INTO agent_bridge_handles
    (session_id, number, bridged_agent_id, caller_run_id,
     opening_run_id, opened_at, reported_sequence)
  SELECT @sessionId, COALESCE(MAX(number), 0) + 1, @bridgedAgentId, @callerRunId, @runId, @openedAt,
         (SELECT COALESCE(MAX(sequence), -1) FROM session_events WHERE session_id = @sessionId)
    FROM agent_bridge_handles WHERE session_id = @sessionId
  RETURNING number";

/// A new direct agent gets its handle when the queue accepts its opening message.
pub fn opening_statement(
    queued: &AgentRunQueuedPayload,
    item: &NewQueueItem,
) -> Option<WriteStatement> {
    let AgentRunQueuedPayload::ResolvedAgent(run) = queued else {
        return None;
    };
    item.body.as_message()?.bridge_task.as_ref()?;
    Some(mint_statement(
        item.session_id,
        run.resolved_agent.agent_id,
        run.parent_run_id?,
        run.run_id,
        &item.now,
    ))
}

/// Registers the opener and the first run by value, independently of rebuilt projections.
pub fn mint_statement(
    session_id: SessionId,
    bridged_agent_id: AgentId,
    caller_run_id: RunId,
    opening_run_id: RunId,
    opened_at: &WireInstant,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(MINT_HANDLE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@bridgedAgentId", bridged_agent_id.text().as_str()),
            text_binding("@callerRunId", caller_run_id.text().as_str()),
            text_binding("@runId", opening_run_id.text().as_str()),
            text_binding("@openedAt", opened_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Whether the queue should keep this agent's next provider binding across turns.
/// Fails on a database read error.
pub fn is_open(
    reader: &Connection,
    session_id: SessionId,
    agent_id: AgentId,
) -> rusqlite::Result<bool> {
    reader
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM agent_bridge_handles
                         WHERE session_id = ?1 AND bridged_agent_id = ?2 AND closed_at IS NULL)",
        )?
        .query_row(
            [session_id.text().as_str(), agent_id.text().as_str()],
            |row| row.get(0),
        )
}

/// A bridge task requires an open handle. A standalone agent can have no
/// handle at all, which is distinct from an explicit close.
/// Fails on a database read error.
pub fn can_reattach(
    reader: &Connection,
    session_id: SessionId,
    agent_id: AgentId,
    has_task: bool,
) -> rusqlite::Result<bool> {
    if is_open(reader, session_id, agent_id)? {
        return Ok(true);
    }
    Ok(!has_task && !reader
        .prepare("SELECT 1 FROM agent_bridge_handles WHERE session_id = ?1 AND bridged_agent_id = ?2")?
        .exists([session_id.text().as_str(), agent_id.text().as_str()])?)
}

/// Close idle and working handles in the session's closing transaction, keeping earlier closes.
pub(crate) fn end_session(session_id: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE agent_bridge_handles SET closed_at = ?2, close_reason = ?3
                            WHERE session_id = ?1 AND closed_at IS NULL",
        ),
        bindings: StatementBindings::Positional(vec![
            session_id.to_string().into(),
            WireInstant::now().as_str().to_owned().into(),
            <&'static str>::from(BridgeHandleCloseReason::SessionEnded)
                .to_owned()
                .into(),
        ]),
        expected_row_count: None,
    }
}

/// The bridge's handles' part of the daemon's schema.
pub(crate) fn schema_part() -> SchemaPart {
    SchemaPart::new(
        "agent_bridge_handles",
        format!(
            "
-- ---------------------------------------------------------------------------
-- agent_bridge_handles: one row per admitted direct conversation, numbered from 1 within
-- its session in the order minted. The agents a row names are kept by value: the agents' list is
-- rebuilt from the log, which deletes its rows, and a handle outlives that rebuild.
-- ---------------------------------------------------------------------------
CREATE TABLE agent_bridge_handles (
  session_id        TEXT NOT NULL,
  number            INTEGER NOT NULL CHECK(number >= 1),
  -- The agent the handle reaches; that agent's newest run is the handle's run.
  bridged_agent_id  TEXT NOT NULL,
  caller_run_id     TEXT NOT NULL,  -- the run whose agent_run minted it
  opening_run_id    TEXT NOT NULL UNIQUE,
  opened_at         TEXT NOT NULL,
  reported_sequence INTEGER NOT NULL DEFAULT -1,
  closed_at         TEXT,           -- NULL while the handle is open
  close_reason      TEXT CHECK(close_reason IN ({close_reasons})),
  CHECK((closed_at IS NULL) = (close_reason IS NULL)),
  PRIMARY KEY (session_id, number)
) STRICT;
CREATE INDEX idx_open_agent_handles ON agent_bridge_handles(session_id, bridged_agent_id)
  WHERE closed_at IS NULL;
",
            close_reasons = sql_list_of_every::<BridgeHandleCloseReason>()
        ),
    )
}
