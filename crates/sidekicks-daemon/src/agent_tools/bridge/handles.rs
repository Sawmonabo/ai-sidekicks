//! The bridge's handles: each one an agent's `agent_run` answered, numbered from 1 within its
//! session in the order minted, resolved only within that session, listed while open and closed
//! once with why. They live in the daemon's database, so a handle resolves after the tool server
//! or the daemon restarts.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::types::Value;
use rusqlite::{OptionalExtension as _, Row, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    optional_text_column, returned_integer, safe_int_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use strum::{EnumString, IntoStaticStr, VariantArray};

/// A handle, the session's open handles, its unfinished runs, a person's steer and the output.
pub(crate) const BRIDGE_HANDLES_STATEMENT_CAPACITY: usize = 5;

// The session's next number is taken in the insert itself, so two mints never share one.
const MINT_HANDLE_SQL: &str = "
  INSERT INTO agent_bridge_handles
    (session_id, number, bridged_agent_id, caller_run_id, opened_at)
  SELECT @sessionId, COALESCE(MAX(number), 0) + 1, @bridgedAgentId, @callerRunId, @openedAt
    FROM agent_bridge_handles WHERE session_id = @sessionId
  RETURNING number";

const HANDLE_COLUMNS: &str =
    "number, bridged_agent_id, caller_run_id, opened_at, closed_at, close_reason";

static SELECT_HANDLE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {HANDLE_COLUMNS} FROM agent_bridge_handles
  WHERE session_id = @sessionId AND number = @number"
    )
});

static SELECT_OPEN_HANDLES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {HANDLE_COLUMNS} FROM agent_bridge_handles
  WHERE session_id = @sessionId AND closed_at IS NULL ORDER BY number"
    )
});

// Read in the close's own write, before its update, so the answer tells an unknown handle from
// one closed already.
const HANDLE_CLOSED_SQL: &str = "SELECT closed_at IS NOT NULL FROM agent_bridge_handles
  WHERE session_id = @sessionId AND number = @number";

const CLOSE_HANDLE_SQL: &str = "UPDATE agent_bridge_handles
  SET closed_at = @closedAt, close_reason = @closeReason
  WHERE session_id = @sessionId AND number = @number AND closed_at IS NULL";

/// Why a handle closed, as the `close_reason` column holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumString, IntoStaticStr, VariantArray)]
#[strum(serialize_all = "camelCase")]
pub(crate) enum BridgeHandleCloseReason {
    /// The agent that opened it closed it with `agent_close`.
    CallerClosed,
    /// The close clock ran out while the handle worked and its caller neither waited nor ran.
    CloseClockRanOut,
    /// The process of the agent that opened it exited.
    CallerExited,
    /// Its session closed, or the session's purge began.
    SessionEnded,
}

/// One stored handle: its number in its session, the agent it reaches, the run that opened it,
/// when it opened, and its close once it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BridgeHandle {
    /// Its number within its session, from 1.
    pub(crate) number: SafeInt<1>,
    /// The agent the handle reaches; that agent's newest run is the handle's run.
    pub(crate) bridged_agent_id: AgentId,
    /// The original caller run, identifying the conversation even for a native helper.
    pub(crate) caller_run_id: RunId,
    /// When it was minted.
    pub(crate) opened_at: WireInstant,
    /// Its close, `None` while it is open.
    pub(crate) close: Option<BridgeHandleClose>,
}

/// When a handle closed and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BridgeHandleClose {
    /// When it closed.
    pub(crate) closed_at: WireInstant,
    /// Why it closed.
    pub(crate) reason: BridgeHandleCloseReason,
}

/// What a close of a handle found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BridgeHandleCloseOutcome {
    /// The handle was open and is closed now.
    Closed,
    /// The handle had closed before; its first close stands.
    AlreadyClosed,
    /// The session holds no handle of that number.
    Unknown,
}

/// Why a handle could not be read or written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BridgeHandleError {
    /// SQLite refused the read, or a stored or returned row does not parse.
    #[error("the bridge's handles could not be read or written")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's task did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The write was not kept.
    #[error(transparent)]
    Write(#[from] WriteError),
}

/// Mints `session_id`'s next handle, reaching `bridged_agent_id` for `caller_run_id`, opened
/// at `opened_at`, and answers its number. Fails with [`BridgeHandleError`] when the write is not
/// kept.
pub(crate) async fn mint_bridge_handle(
    writer: &DatabaseWriter,
    session_id: SessionId,
    bridged_agent_id: AgentId,
    caller_run_id: RunId,
    opened_at: &WireInstant,
) -> Result<SafeInt<1>, BridgeHandleError> {
    let results = writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(MINT_HANDLE_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                text_binding("@bridgedAgentId", bridged_agent_id.text().as_str()),
                text_binding("@callerRunId", caller_run_id.text().as_str()),
                text_binding("@openedAt", opened_at.as_str()),
            ]),
            expected_row_count: Some(1),
        }])
        .await?;
    let number = returned_integer(&results[0].rows[0], 0)?;
    Ok(u64::try_from(number)
        .ok()
        .and_then(SafeInt::new)
        .expect("the table holds handle numbers from 1"))
}

/// `session_id`'s handle `number`, or `None` when the session holds none of that number, a
/// handle of another session included. Fails with [`BridgeHandleError`] when the read fails.
pub(crate) async fn resolve_bridge_handle(
    reads: &DatabaseReadPool,
    session_id: SessionId,
    number: SafeInt<1>,
) -> Result<Option<BridgeHandle>, BridgeHandleError> {
    reads
        .read(ReadLength::Short, move |connection| {
            let session = session_id.text();
            let mut statement = connection.prepare_cached(SELECT_HANDLE_SQL.as_str())?;
            let handle = statement
                .query_row(
                    named_params! {
                        "@sessionId": session.as_str(),
                        "@number": i64::from(number),
                    },
                    handle_row,
                )
                .optional()?;
            Ok::<_, BridgeHandleError>(handle)
        })
        .await
}

/// `session_id`'s open handles in number order, as `agent_list` lists them. Fails with
/// [`BridgeHandleError`] when the read fails.
pub(crate) async fn list_open_bridge_handles(
    reads: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Vec<BridgeHandle>, BridgeHandleError> {
    reads
        .read(ReadLength::Short, move |connection| {
            let session = session_id.text();
            let mut statement = connection.prepare_cached(SELECT_OPEN_HANDLES_SQL.as_str())?;
            let handles = statement
                .query_map(named_params! { "@sessionId": session.as_str() }, handle_row)?
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, BridgeHandleError>(handles)
        })
        .await
}

/// Closes `session_id`'s handle `number` at `closed_at` for `reason`, and answers what the close
/// found; a handle closed already keeps its first close. Fails with [`BridgeHandleError`] when
/// the write is not kept.
pub(crate) async fn close_bridge_handle(
    writer: &DatabaseWriter,
    session_id: SessionId,
    number: SafeInt<1>,
    reason: BridgeHandleCloseReason,
    closed_at: &WireInstant,
) -> Result<BridgeHandleCloseOutcome, BridgeHandleError> {
    let mut close = key_bindings(session_id, number);
    close.push(text_binding("@closedAt", closed_at.as_str()));
    close.push(text_binding("@closeReason", <&'static str>::from(reason)));
    let results = writer
        .write(vec![
            WriteStatement {
                sql: Cow::Borrowed(HANDLE_CLOSED_SQL),
                bindings: StatementBindings::Named(key_bindings(session_id, number)),
                expected_row_count: None,
            },
            WriteStatement {
                sql: Cow::Borrowed(CLOSE_HANDLE_SQL),
                bindings: StatementBindings::Named(close),
                expected_row_count: None,
            },
        ])
        .await?;
    Ok(match results[0].rows.first() {
        None => BridgeHandleCloseOutcome::Unknown,
        Some(row) if returned_integer(row, 0)? == 1 => BridgeHandleCloseOutcome::AlreadyClosed,
        Some(_) => BridgeHandleCloseOutcome::Closed,
    })
}

// A row of `HANDLE_COLUMNS`; the table's check keeps the close's time and reason set together.
fn handle_row(row: &Row<'_>) -> rusqlite::Result<BridgeHandle> {
    let closed_at = optional_text_column(row, 4, WireInstant::try_from)?;
    let reason = optional_text_column(row, 5, |text| text.parse::<BridgeHandleCloseReason>())?;
    Ok(BridgeHandle {
        number: safe_int_column(row, 0)?,
        bridged_agent_id: text_column(row, 1, |text| AgentId::new(&text))?,
        caller_run_id: text_column(row, 2, |text| RunId::new(&text))?,
        opened_at: text_column(row, 3, WireInstant::try_from)?,
        close: closed_at
            .zip(reason)
            .map(|(closed_at, reason)| BridgeHandleClose { closed_at, reason }),
    })
}

// The bindings that name one handle: its session and its number in it.
fn key_bindings(session_id: SessionId, number: SafeInt<1>) -> Vec<(Cow<'static, str>, Value)> {
    vec![
        text_binding("@sessionId", session_id.text().as_str()),
        (Cow::Borrowed("@number"), Value::Integer(i64::from(number))),
    ]
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::agent::definition::AgentId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, test_run_id, test_session_id,
    };
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};

    use super::{
        BRIDGE_HANDLES_STATEMENT_CAPACITY, BridgeHandleCloseOutcome, BridgeHandleCloseReason,
        close_bridge_handle, list_open_bridge_handles, mint_bridge_handle, resolve_bridge_handle,
    };
    use crate::daemon::schema::schema_parts;

    async fn open_writer(database: &TestDatabase) -> DatabaseWriter {
        DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database")
    }

    fn open_reads(database: &TestDatabase) -> DatabaseReadPool {
        DatabaseReadPool::new(database.path(), BRIDGE_HANDLES_STATEMENT_CAPACITY)
    }

    fn agent() -> AgentId {
        AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id")
    }

    fn number(value: u64) -> SafeInt<1> {
        SafeInt::new(value).expect("the test names a handle number from 1")
    }

    // Each session counts its handles from 1 apart from the others, and a handle resolves once the
    // database is closed and opened again, as after a daemon restart. Killed by keeping the
    // handles in memory, or by numbering them across sessions.
    #[tokio::test]
    async fn handles_count_per_session_and_resolve_after_the_database_reopens() {
        let database = TestDatabase::new(schema_parts());
        let writer = open_writer(&database).await;
        let (first_session, second_session) = (test_session_id(), test_session_id());
        let (caller, bridged) = (test_run_id(), agent());
        let opened_at = WireInstant::now();
        let mut minted = Vec::new();
        for session_id in [first_session, first_session, second_session, first_session] {
            minted.push(
                mint_bridge_handle(&writer, session_id, bridged, caller, &opened_at)
                    .await
                    .expect("the handle is minted"),
            );
        }
        assert_eq!(minted, [1, 2, 1, 3].map(number));
        writer.close(None).await.expect("the writer closes");
        drop(writer);

        let _reopened = open_writer(&database).await;
        let handle = resolve_bridge_handle(&open_reads(&database), first_session, number(2))
            .await
            .expect("the handle is read")
            .expect("the handle resolves after the restart");
        assert_eq!(handle.number, number(2));
        assert_eq!(handle.bridged_agent_id, bridged);
        assert_eq!(handle.caller_run_id, caller);
        assert_eq!(handle.opened_at, opened_at);
        assert_eq!(handle.close, None);
    }

    // A handle answers only within the session that minted it. Killed by resolving by number
    // alone.
    #[tokio::test]
    async fn a_handle_of_another_session_reads_as_unknown() {
        let database = TestDatabase::new(schema_parts());
        let writer = open_writer(&database).await;
        let reads = open_reads(&database);
        let (minting_session, other_session) = (test_session_id(), test_session_id());
        let minted = mint_bridge_handle(
            &writer,
            minting_session,
            agent(),
            test_run_id(),
            &WireInstant::now(),
        )
        .await
        .expect("the handle is minted");

        let from_other = resolve_bridge_handle(&reads, other_session, minted)
            .await
            .expect("the handle is read");
        assert_eq!(from_other, None);
        let from_its_own = resolve_bridge_handle(&reads, minting_session, minted)
            .await
            .expect("the handle is read");
        assert!(from_its_own.is_some());
    }

    // agent_list's read leaves out a closed handle, a second close keeps the first one's reason,
    // and a number the session never minted reads as unknown. Killed by listing every row, or by
    // closing a closed handle again.
    #[tokio::test]
    async fn the_open_list_leaves_out_a_closed_handle() {
        let database = TestDatabase::new(schema_parts());
        let writer = open_writer(&database).await;
        let reads = open_reads(&database);
        let session_id = test_session_id();
        for _ in 0..3 {
            mint_bridge_handle(
                &writer,
                session_id,
                agent(),
                test_run_id(),
                &WireInstant::now(),
            )
            .await
            .expect("the handle is minted");
        }
        let closed_at = WireInstant::now();

        assert_eq!(
            close_bridge_handle(
                &writer,
                session_id,
                number(2),
                BridgeHandleCloseReason::CallerClosed,
                &closed_at,
            )
            .await
            .expect("the close is kept"),
            BridgeHandleCloseOutcome::Closed
        );
        let open: Vec<_> = list_open_bridge_handles(&reads, session_id)
            .await
            .expect("the open handles are read")
            .into_iter()
            .map(|handle| handle.number)
            .collect();
        assert_eq!(open, [number(1), number(3)]);

        assert_eq!(
            close_bridge_handle(
                &writer,
                session_id,
                number(2),
                BridgeHandleCloseReason::CloseClockRanOut,
                &WireInstant::now(),
            )
            .await
            .expect("the close is kept"),
            BridgeHandleCloseOutcome::AlreadyClosed
        );
        assert_eq!(
            close_bridge_handle(
                &writer,
                session_id,
                number(9),
                BridgeHandleCloseReason::CallerClosed,
                &WireInstant::now(),
            )
            .await
            .expect("the close is kept"),
            BridgeHandleCloseOutcome::Unknown
        );
        let first_close = resolve_bridge_handle(&reads, session_id, number(2))
            .await
            .expect("the handle is read")
            .and_then(|handle| handle.close)
            .expect("the handle is closed");
        assert_eq!(first_close.reason, BridgeHandleCloseReason::CallerClosed);
        assert_eq!(first_close.closed_at, closed_at);
    }
}
