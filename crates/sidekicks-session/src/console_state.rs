//! A session's own console settings, over the `session_console_state` table: the advisor a session
//! on a provider that offers an advisor keeps from its creation or, where no one picked one, from
//! what the provider resolved at its first start, changed only by the session's advisor command;
//! the Build or Plan mode the session was last moved to; the session's own bound on the steps one
//! turn may take; and the `Auto memory` switch, unset until the person first sets it. Every process
//! the daemon starts for the session reads the advisor at launch, opens in the mode and, once the
//! switch is set, carries it, and `session.read` answers with the step bound.

use std::borrow::Cow;
use std::error::Error;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::machine::settings::MACHINE_SETTINGS_NAME_MAX_LEN;
use sidekicks_contracts::session::controls::methods::{AutoCompactPercent, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::port::session_advisor_store::SessionAdvisorStore;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_real_column, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::DatabaseWriter;

use crate::directory::lookups::write_while_session_exists;

/// The row a session on a provider that offers an advisor is born with when the person picked its
/// advisor: a model, or `NULL` for off. Never written for an unpicked session, whose advisor the
/// provider resolves at its first start. It binds the session id, the advisor and the time, in
/// that order.
pub(crate) const INSERT_CONSOLE_STATE_SQL: &str = "INSERT INTO session_console_state
  (session_id, advisor_model, advisor_set, updated_at) VALUES (?, ?, 1, ?)";

// A session born on a provider without an advisor has no row until its first change needs one.
const UPSERT_ADVISOR_MODEL_SQL: &str = "INSERT INTO session_console_state
  (session_id, advisor_model, advisor_set, updated_at)
  VALUES (@sessionId, @advisorModel, 1, @updatedAt)
  ON CONFLICT(session_id) DO UPDATE SET advisor_model = excluded.advisor_model,
    advisor_set = 1, updated_at = excluded.updated_at";

// The advisor the provider resolved fills only a row whose advisor no one set.
const RECORD_RESOLVED_ADVISOR_SQL: &str = "INSERT INTO session_console_state
  (session_id, advisor_model, advisor_set, updated_at)
  VALUES (@sessionId, @advisorModel, 1, @updatedAt)
  ON CONFLICT(session_id) DO UPDATE SET advisor_model = excluded.advisor_model,
    advisor_set = 1, updated_at = excluded.updated_at
  WHERE session_console_state.advisor_set = 0";

const UPSERT_SESSION_MODE_SQL: &str = "INSERT INTO session_console_state
  (session_id, session_mode, updated_at) VALUES (@sessionId, @sessionMode, @updatedAt)
  ON CONFLICT(session_id) DO UPDATE
    SET session_mode = excluded.session_mode, updated_at = excluded.updated_at";

const UPSERT_MAX_STEPS_PER_TURN_SQL: &str = "INSERT INTO session_console_state
  (session_id, max_steps_per_turn, updated_at) VALUES (@sessionId, @maxStepsPerTurn, @updatedAt)
  ON CONFLICT(session_id) DO UPDATE
    SET max_steps_per_turn = excluded.max_steps_per_turn, updated_at = excluded.updated_at";

const UPSERT_AUTO_MEMORY_SQL: &str = "INSERT INTO session_console_state
  (session_id, auto_memory, updated_at) VALUES (@sessionId, @autoMemory, @updatedAt)
  ON CONFLICT(session_id) DO UPDATE
    SET auto_memory = excluded.auto_memory, updated_at = excluded.updated_at";

/// The advisors a provider resolved, kept on each session's console state through the database
/// writer.
pub struct ConsoleStateAdvisors(pub Arc<DatabaseWriter>);

/// The statement storing the advisor the session's advisor command set, `None` for off,
/// committed in its event's own write.
pub(crate) fn advisor_model_change_statement(
    session_id: &SessionId,
    advisor_model: Option<&str>,
    updated_at: &str,
) -> WriteStatement {
    advisor_statement(
        UPSERT_ADVISOR_MODEL_SQL,
        session_id,
        advisor_model,
        updated_at,
    )
}

/// The session's own advisor: `None` when the session's advisor was never set, `Some(None)` when it
/// is off. Fails when the read fails.
#[expect(
    clippy::option_option,
    reason = "a session with no advisor of its own differs from one whose advisor is off"
)]
pub(crate) fn read_session_advisor_model(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<Option<String>>> {
    reader
        .prepare_cached(
            "SELECT advisor_model FROM session_console_state
  WHERE session_id = ? AND advisor_set = 1",
        )?
        .query_row([session_id.text().as_str()], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()
}

impl SessionAdvisorStore for ConsoleStateAdvisors {
    /// Keeps the resolved advisor while the session has a directory row, so a purged session gains
    /// no row; fails with `session.notFound` for one without.
    fn record_resolved(
        &self,
        session_id: SessionId,
        advisor_model: Option<String>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let statement = advisor_statement(
                RECORD_RESOLVED_ADVISOR_SQL,
                &session_id,
                advisor_model.as_deref(),
                WireInstant::now().as_str(),
            );
            write_while_session_exists(&self.0, &session_id, statement).await?;
            Ok(())
        }
        .boxed()
    }
}

/// The statement storing the mode a `session.mode.update` moved the session to, which its next
/// process opens in.
pub fn session_mode_change_statement(
    session_id: &SessionId,
    session_mode: SessionMode,
    updated_at: &str,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UPSERT_SESSION_MODE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@sessionMode", <&'static str>::from(session_mode)),
            text_binding("@updatedAt", updated_at),
        ]),
        expected_row_count: None,
    }
}

/// The statement storing the session's own bound on the steps one turn may take, `None` clearing
/// it so the machine's own value applies, read from the session's next turn.
pub fn max_steps_per_turn_change_statement(
    session_id: &SessionId,
    max_steps_per_turn: Option<SafeInt<1>>,
    updated_at: &str,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UPSERT_MAX_STEPS_PER_TURN_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            (
                Cow::Borrowed("@maxStepsPerTurn"),
                max_steps_per_turn.map_or(Value::Null, |bound| Value::Integer(bound.into())),
            ),
            text_binding("@updatedAt", updated_at),
        ]),
        expected_row_count: None,
    }
}

/// The statement storing the session's own `Auto memory` switch, on or off, committed in the
/// caller's own write; nothing sets the switch back to unset.
pub fn auto_memory_change_statement(
    session_id: &SessionId,
    is_enabled: bool,
    updated_at: &str,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UPSERT_AUTO_MEMORY_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            (
                Cow::Borrowed("@autoMemory"),
                Value::Integer(i64::from(is_enabled)),
            ),
            text_binding("@updatedAt", updated_at),
        ]),
        expected_row_count: None,
    }
}

/// The session's selected compaction point. Fails on a bad stored value or a failed read.
pub(crate) fn read_auto_compact(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<AutoCompactPercent>> {
    reader
        .prepare_cached(
            "SELECT auto_compact_percent FROM session_console_state WHERE session_id = ?",
        )?
        .query_row([session_id.text().as_str()], |row| {
            optional_real_column(row, 0, "auto compact percent", AutoCompactPercent::new)
        })
        .optional()
        .map(Option::flatten)
}

/// The session's own compaction point, or `None` to follow its provider again.
pub(crate) fn auto_compact_change_statement(
    session_id: &SessionId,
    percent: Option<AutoCompactPercent>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "INSERT INTO session_console_state
          (session_id, auto_compact_percent, updated_at) VALUES (@sessionId, @percent, @updatedAt)
          ON CONFLICT(session_id) DO UPDATE
            SET auto_compact_percent = excluded.auto_compact_percent,
                updated_at = excluded.updated_at",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            (
                Cow::Borrowed("@percent"),
                Value::from(percent.map(AutoCompactPercent::get)),
            ),
            text_binding("@updatedAt", WireInstant::now().as_str()),
        ]),
        expected_row_count: None,
    }
}

/// A saved local override survives account and provider changes, even when calls currently
/// follow the provider. Fails on a database error or malformed preference.
pub(crate) fn read_session_call_voice(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>> {
    let value = reader
        .prepare_cached("SELECT call_voice FROM session_console_state WHERE session_id = ?")?
        .query_row([session_id.text().as_str()], |row| {
            optional_text_column(row, 0, FreeFormText::new)
        })
        .optional()?;
    Ok(value.flatten())
}

/// The mode the session was last moved to, Build for a session never moved. Fails when the read
/// fails or the stored text names no mode.
pub fn read_session_mode(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<SessionMode> {
    let session_mode = reader
        .prepare_cached("SELECT session_mode FROM session_console_state WHERE session_id = ?")?
        .query_row([session_id.text().as_str()], |row| {
            text_column(row, 0, closed_word)
        })
        .optional()?;
    Ok(session_mode.unwrap_or(SessionMode::Build))
}

/// The session's own bound on the steps one turn may take, `None` where the person set none or the
/// session has no row. Fails when the read fails, and with
/// `rusqlite::Error::FromSqlConversionFailure`, naming the value, for a stored bound outside 1 to
/// 2^53 − 1.
pub fn read_session_max_steps_per_turn(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<SafeInt<1>>> {
    let max_steps_per_turn = reader
        .prepare_cached(
            "SELECT max_steps_per_turn FROM session_console_state WHERE session_id = ?",
        )?
        .query_row([session_id.text().as_str()], |row| {
            if row.get_ref(0)?.data_type() == Type::Null {
                Ok(None)
            } else {
                safe_int_column::<1>(row, 0).map(Some)
            }
        })
        .optional()?;
    Ok(max_steps_per_turn.flatten())
}

/// The session's own choice, absent when its provider default decides. Fails on a bad read.
pub fn read_session_auto_memory(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<bool>> {
    let auto_memory = reader
        .prepare_cached("SELECT auto_memory FROM session_console_state WHERE session_id = ?")?
        .query_row([session_id.text().as_str()], |row| {
            row.get::<_, Option<bool>>(0)
        })
        .optional()?;
    Ok(auto_memory.flatten())
}
fn advisor_statement(
    sql: &'static str,
    session_id: &SessionId,
    advisor_model: Option<&str>,
    updated_at: &str,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            nullable_text_binding("@advisorModel", advisor_model),
            text_binding("@updatedAt", updated_at),
        ]),
        expected_row_count: None,
    }
}
