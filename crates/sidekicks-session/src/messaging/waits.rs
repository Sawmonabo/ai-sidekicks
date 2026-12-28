//! The waits: what each session waits on, one row per awaited session of one waiting call, kept so
//! the call is answered or its session woken at the first of them to finish or need the person,
//! after a restart too.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::{Row, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionWaitEnd;
use sidekicks_contracts::session::peer::PeerTarget;
use sidekicks_contracts::session::peer::wait::PeerWaitResponse;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::agent_tools::AgentToolWait;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::database::writer::messages::WriteJob;
use sidekicks_store::database::writer::{DatabaseWriter, PendingWrite};
use sidekicks_store::events::session::ownership::writable_sql;

use crate::directory::lookups::session_exists_statement;
use crate::messaging::SessionMessagingError;

/// The statements the store's reads run: a session's waits, the calls waiting on a session, and
/// every wait.
pub const SESSION_WAIT_STORE_STATEMENT_CAPACITY: usize = 3;

/// Deletes waits of the purged caller. Calls waiting on it stay until answered as deleted.
pub const DELETE_SESSION_WAITS_SQL: &str =
    "DELETE FROM session_waits WHERE session_id = @sessionId";

// A standalone peer wait carries its route. A waiting send commits the outbound
// binding before its wait, and settlement uses that exact route even after delivery.
// Neither a scoped peer ID nor a terminal address owns a local session with the same ID.
const HOSTED_TARGET: &str = "json_extract(pending.target,'$.terminal_provider') IS NULL
    AND json_extract(pending.target,'$.remote') IS NULL
    AND NOT EXISTS (
      SELECT 1 FROM session_peer_deliveries AS peer
      WHERE peer.message_id=pending.message_id AND json_extract(peer.binding,'$.outgoing')=1
        AND json_extract(peer.binding,'$.route.source')=pending.session_id
        AND json_extract(peer.binding,'$.peer')=pending.awaited_session_id)";

/// A selected result still needs the hosted caller's and sender's logs until
/// settlement retires the wait. Supply a bound session ID or column.
pub fn wait_holds_session_sql(session: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM session_waits AS pending
           WHERE (pending.session_id={session} AND pending.caller_run<>'')
              OR (pending.awaited_session_id={session} AND {HOSTED_TARGET}))"
    )
}

// A transfer can freeze either session after directory selection. The expected
// count rolls back the whole registration on a frozen endpoint or a repeated
// call, preserving the original wake ID and any outcome already selected.
static RECORD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_waits
          (session_id, tool_call_id, awaited_session_id, form, created_at, target, message_id)
         SELECT pending.session_id, @toolCallId, pending.awaited_session_id, @form, @createdAt,
                pending.target, pending.message_id
         FROM (SELECT @sessionId AS session_id, value AS target,
                      json_extract(value,'$.session_id') AS awaited_session_id,
                      json_extract(value,'$.message_id') AS message_id FROM json_each(@targets)
              ) AS pending
         WHERE (json_extract(pending.target,'$.caller_run') IS NULL OR {caller_writable})
           AND (NOT ({HOSTED_TARGET}) OR {target_writable})
         ON CONFLICT (session_id, caller_run, tool_call_id, awaited_session_id) DO NOTHING",
        caller_writable = writable_sql("pending.session_id"),
        target_writable = writable_sql("pending.awaited_session_id"),
    )
});

const SELECT_OF_SESSION_SQL: &str = "SELECT session_id, tool_call_id, target, form,
    created_at, turn_record, received
  FROM session_waits WHERE session_id = @sessionId
  ORDER BY created_at, tool_call_id, awaited_session_id";

const SELECT_ON_SESSION_SQL: &str = "SELECT session_id, tool_call_id, target, form,
    created_at, turn_record, received
  FROM session_waits WHERE awaited_session_id = @sessionId
  ORDER BY created_at, session_id, tool_call_id";

const SELECT_EVERY_SQL: &str = "SELECT session_id, tool_call_id, target, form,
    created_at, turn_record, received
  FROM session_waits ORDER BY created_at, session_id, tool_call_id, awaited_session_id";

const DELETE_CALL_SQL: &str =
    "DELETE FROM session_waits WHERE session_id = @sessionId AND tool_call_id = @toolCallId
      AND caller_run=COALESCE(@callerRun,'') AND EXISTS (
        SELECT 1 FROM session_waits AS registered
        WHERE registered.session_id=@sessionId AND registered.tool_call_id=@toolCallId
          AND registered.caller_run=COALESCE(@callerRun,'')
          AND json_extract(registered.target,'$.wake_id')=@wake)";

/// A standalone wait never sends a message. Retain the owner's verified
/// identity and turn here instead of inventing a delivery to track it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerWait {
    /// The receiving computer.
    pub machine: MachineId,
    /// The account and both authenticated keys at selection.
    pub pin: String,
    /// The owner's unscoped session identity.
    pub target: PeerTarget,
    /// Either an immediate outcome or the exact turn to continue observing.
    pub selection: PeerWaitResponse,
}

/// The session a wait follows, kept even if its entry disappears while the service is away.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitTarget {
    /// The original tool row. A terminal caller has no hosted run.
    pub caller_run: Option<RunId>,
    /// Stable notification id, also used after recovery.
    pub wake_id: QueueItemId,
    /// The session's directory id.
    pub session_id: SessionId,
    /// The name the caller saw.
    pub name: String,
    /// A terminal conversation must be read from its provider across a restart.
    pub terminal_provider: Option<ProviderId>,
    /// A standalone observation on another computer. Sends follow their own receipt.
    pub remote: Option<PeerWait>,
    /// Once selected, only this result may be delivered, even on restart.
    pub result: Option<SessionWaitEnd>,
    /// The message whose turn the caller waits for, absent for a standalone wait.
    pub message_id: Option<QueueItemId>,
    /// Whether this message started a new session.
    pub started: bool,
}

/// One awaited session of one waiting call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionWait {
    /// The waiting session.
    pub session_id: SessionId,
    /// The provider's id of the call that waits.
    pub tool_call_id: ToolCallId,
    /// The session it waits on.
    pub target: WaitTarget,
    /// The provider turn or daemon run that took the message.
    pub turn_record: Option<String>,
    /// The receiver took this send, even if it joined a turn without a provider record.
    pub received: bool,
    /// How the waiting session's provider waits.
    pub form: AgentToolWait,
    /// When the wait began.
    pub created_at: WireInstant,
}

/// Commit the receiving turn alongside the receipt. A restart after delivery must not
/// attach the wait to a newer turn.
pub fn receive_statement(
    session: SessionId,
    call: &ToolCallId,
    caller_run: Option<RunId>,
    target: SessionId,
    message_id: &str,
    turn: Option<&str>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE session_waits SET turn_record=@turn,received=1
            WHERE session_id=@session AND tool_call_id=@call AND caller_run=COALESCE(@callerRun,'')
              AND awaited_session_id=@target AND message_id=@message AND received=0",
        ),
        bindings: StatementBindings::Named(vec![
            nullable_text_binding("@turn", turn),
            text_binding("@session", session.text().as_str()),
            text_binding("@call", call.as_str()),
            nullable_text_binding("@callerRun", caller_run.map(|id| id.to_string()).as_deref()),
            text_binding("@target", target.text().as_str()),
            text_binding("@message", message_id),
        ]),
        expected_row_count: None,
    }
}

/// Reads the waits through the daemon's read pool and writes them through its writer.
pub struct SessionWaitStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
}

impl SessionWaitStore {
    /// The store reading through `pool` and writing through `writer`.
    pub fn new(pool: Arc<DatabaseReadPool>, writer: Arc<DatabaseWriter>) -> Self {
        Self { pool, writer }
    }

    /// Records that `session_id`'s call `tool_call_id` waits, in `form`, on each of
    /// `targets`, one row each in one write. Fails with
    /// [`SessionMessagingError::Write`]: `session.notFound` for a waiting session this daemon
    /// holds no row for, or the write not kept.
    pub async fn record(
        &self,
        session_id: &SessionId,
        tool_call_id: &ToolCallId,
        form: AgentToolWait,
        targets: &[WaitTarget],
        is_terminal: bool,
    ) -> Result<(), SessionMessagingError> {
        let mut statements = Vec::new();
        if !is_terminal {
            statements.push(session_exists_statement(session_id));
        }
        statements.push(Self::registration(session_id, tool_call_id, form, targets));
        self.writer.write(statements).await?;
        Ok(())
    }

    /// A waiting send commits this with its first accepted delivery or paused queue entry.
    pub fn registration(
        session_id: &SessionId,
        tool_call_id: &ToolCallId,
        form: AgentToolWait,
        targets: &[WaitTarget],
    ) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(&RECORD_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@toolCallId", tool_call_id.as_str()),
                text_binding("@form", <&'static str>::from(form)),
                text_binding("@createdAt", WireInstant::now().as_str()),
                json_list_binding("@targets", &targets),
            ]),
            expected_row_count: Some(targets.len()),
        }
    }

    /// Keep only the winning result until the caller receives it. The guarded
    /// update must succeed in the same commit as retiring the other targets.
    pub fn select(
        session: SessionId,
        call: &ToolCallId,
        target: &WaitTarget,
        end: &SessionWaitEnd,
    ) -> Vec<WriteStatement> {
        let scope = || {
            vec![
                text_binding("@session", session.text().as_str()),
                text_binding("@call", call.as_str()),
                text_binding("@target", target.session_id.text().as_str()),
                nullable_text_binding(
                    "@callerRun",
                    target.caller_run.map(|id| id.to_string()).as_deref(),
                ),
            ]
        };
        let mut bindings = scope();
        bindings.push(text_binding("@wake", target.wake_id.text().as_str()));
        bindings.push(text_binding(
            "@result",
            &serde_json::to_string(end).expect("a wait outcome serializes"),
        ));
        vec![
            WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_waits SET target=json_set(target,'$.result',json(@result))
                    WHERE session_id=@session AND tool_call_id=@call
                      AND caller_run=COALESCE(@callerRun,'') AND awaited_session_id=@target
                      AND json_extract(target,'$.wake_id')=@wake
                      AND json_extract(target,'$.result') IS NULL",
                ),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: Some(1),
            },
            WriteStatement {
                sql: Cow::Borrowed(
                    "DELETE FROM session_waits WHERE session_id=@session AND tool_call_id=@call
                      AND caller_run=COALESCE(@callerRun,'') AND awaited_session_id<>@target",
                ),
                bindings: StatementBindings::Named(scope()),
                expected_row_count: None,
            },
        ]
    }

    /// Pin the first run or provider turn observed across daemon restarts.
    pub async fn bind_turn(
        &self,
        session: SessionId,
        call: &ToolCallId,
        target: &WaitTarget,
        turn: &str,
    ) -> Result<(), SessionMessagingError> {
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "UPDATE session_waits SET turn_record=@turn
                WHERE session_id=@session AND tool_call_id=@call AND awaited_session_id=@target
                  AND caller_run=COALESCE(@callerRun,'') AND json_extract(target,'$.wake_id')=@wake
                  AND turn_record IS NULL",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@turn", turn),
                    text_binding("@session", session.text().as_str()),
                    text_binding("@call", call.as_str()),
                    text_binding("@target", target.session_id.text().as_str()),
                    nullable_text_binding(
                        "@callerRun",
                        target.caller_run.map(|id| id.to_string()).as_deref(),
                    ),
                    text_binding("@wake", target.wake_id.text().as_str()),
                ]),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }

    /// What `session_id` waits on, oldest first. Fails with [`SessionMessagingError::Database`]
    /// or [`SessionMessagingError::Pool`] when the read does.
    pub async fn waits_of(
        &self,
        session_id: SessionId,
    ) -> Result<Vec<SessionWait>, SessionMessagingError> {
        self.read_waits(SELECT_OF_SESSION_SQL, Some(session_id))
            .await
    }

    /// The waits on `awaited_session_id`, one per waiting call, which its finish or its need of
    /// the person answers or wakes. Fails as [`SessionWaitStore::waits_of`] does.
    pub async fn waits_on(
        &self,
        awaited_session_id: SessionId,
    ) -> Result<Vec<SessionWait>, SessionMessagingError> {
        self.read_waits(SELECT_ON_SESSION_SQL, Some(awaited_session_id))
            .await
    }

    /// Every wait the daemon keeps, which its start reads to wake each one still owed. Fails as
    /// [`SessionWaitStore::waits_of`] does.
    pub async fn every_wait(&self) -> Result<Vec<SessionWait>, SessionMessagingError> {
        self.read_waits(SELECT_EVERY_SQL, None).await
    }

    /// Removes every row of this exact call once it is answered or canceled. Fails with
    /// [`SessionMessagingError::Write`] when the write is not kept.
    pub async fn remove_call(
        &self,
        session_id: &SessionId,
        tool_call_id: &ToolCallId,
        caller_run: Option<RunId>,
        wake: QueueItemId,
    ) -> Result<(), SessionMessagingError> {
        self.enqueue_removal(session_id, tool_call_id, caller_run, wake)?
            .await?;
        Ok(())
    }

    /// Queue the same guarded removal synchronously when no caller remains to await it.
    /// Fails immediately when the writer cannot accept the request.
    pub fn enqueue_removal(
        &self,
        session_id: &SessionId,
        tool_call_id: &ToolCallId,
        caller_run: Option<RunId>,
        wake: QueueItemId,
    ) -> Result<PendingWrite, SessionMessagingError> {
        let statement = WriteStatement {
            sql: Cow::Borrowed(DELETE_CALL_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@toolCallId", tool_call_id.as_str()),
                nullable_text_binding("@callerRun", caller_run.map(|id| id.to_string()).as_deref()),
                text_binding("@wake", wake.text().as_str()),
            ]),
            expected_row_count: None,
        };
        Ok(self.writer.enqueue(
            WriteJob {
                statements: vec![statement],
                events: Vec::new(),
            },
            None,
        )?)
    }

    // The waits `sql` selects, its `@sessionId` bound to `session_id` where it takes one.
    async fn read_waits(
        &self,
        sql: &'static str,
        session_id: Option<SessionId>,
    ) -> Result<Vec<SessionWait>, SessionMessagingError> {
        self.pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(sql)?;
                let waits = match &session_id {
                    Some(session_id) => statement.query_map(
                        named_params! { "@sessionId": session_id.text().as_str() },
                        session_wait_of_row,
                    )?,
                    None => statement.query_map([], session_wait_of_row)?,
                };
                waits
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(SessionMessagingError::from)
            })
            .await
    }
}

// A wait from a row in the columns every read here selects, in their order.
fn session_wait_of_row(row: &Row<'_>) -> rusqlite::Result<SessionWait> {
    Ok(SessionWait {
        session_id: text_column(row, 0, |text| SessionId::new(&text))?,
        tool_call_id: text_column(row, 1, ToolCallId::new)?,
        target: text_column(row, 2, |text| serde_json::from_str(&text))?,
        turn_record: row.get(5)?,
        received: row.get(6)?,
        form: text_column(row, 3, closed_word)?,
        created_at: text_column(row, 4, WireInstant::try_from)?,
    })
}
