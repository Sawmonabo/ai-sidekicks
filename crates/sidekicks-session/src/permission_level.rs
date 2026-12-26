//! Session access. The gate and every opening read the effective level. A temporary move
//! from Reviewed to Ask or Read-only retains the choice to restore when the provider allows it.

use std::borrow::Cow;

use rusqlite::Connection;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};

/// The level in effect and the person's choice, read and committed together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionPermission {
    /// The access in force.
    pub effective: PermissionLevel,
    /// The level to try when the provider's capabilities change.
    pub requested: PermissionLevel,
}

impl SessionPermission {
    /// Personal defaults remain readable while signed out. They can retain a
    /// Reviewed preference but cannot grant automatic review.
    pub(crate) fn starting(
        requested: PermissionLevel,
        effective: PermissionLevel,
        authenticated: bool,
    ) -> Self {
        let effective = if effective == PermissionLevel::Reviewed && !authenticated {
            PermissionLevel::Ask
        } else {
            effective
        };
        Self::at(Some(requested), effective)
    }

    /// Retain only a Reviewed choice temporarily constrained to Ask or Read-only.
    pub fn at(requested: Option<PermissionLevel>, effective: PermissionLevel) -> Self {
        let requested = match (requested, effective) {
            (Some(PermissionLevel::Reviewed), PermissionLevel::Ask | PermissionLevel::Readonly) => {
                PermissionLevel::Reviewed
            }
            _ => effective,
        };
        Self {
            effective,
            requested,
        }
    }
}

/// The statement storing the level a session moved to; the write refuses a session with no row.
pub fn permission_level_change_statement(
    session_id: &SessionId,
    level: SessionPermission,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE sessions SET permission_level = @permissionLevel,
                requested_permission_level = @requested WHERE id = @sessionId",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@permissionLevel", <&'static str>::from(level.effective)),
            nullable_text_binding(
                "@requested",
                (level.requested != level.effective)
                    .then_some(<&'static str>::from(level.requested)),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// Reads the session's access. A missing or unreadable row cannot authorize a run.
pub fn read_session_permission_level(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<PermissionLevel> {
    Ok(read_session_permission(reader, session_id)?.effective)
}

/// Reads the person's choice and current access. A missing or unreadable row fails the read.
pub fn read_session_permission(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<SessionPermission> {
    reader
        .prepare_cached(
            "SELECT permission_level, requested_permission_level FROM sessions WHERE id = ?",
        )?
        .query_row([session_id.text().as_str()], |row| {
            let effective = text_column(row, 0, closed_word)?;
            let requested = optional_text_column(row, 1, closed_word)?.unwrap_or(effective);
            Ok(SessionPermission {
                effective,
                requested,
            })
        })
}
