//! The brief delivered across a provider change. Its text stays local to the session and is
//! read only when the person opens the change in the transcript.

use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_contracts::agent::provider_binding::SwitchId;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::unsigned_integer_column;

/// Stores just the delivered brief in the switch's settlement transaction. Each page starts on a
/// character boundary so the transcript can seek by byte offset without loading the whole brief.
pub fn store_hand_over_brief(
    session_id: &SessionId,
    switch_id: &SwitchId,
    text: &str,
) -> impl Iterator<Item = WriteStatement> {
    let mut start = 0;
    std::iter::from_fn(move || {
        if start == text.len() {
            return None;
        }
        let end = text.floor_char_boundary((start + PAGE_MAX_BYTES).min(text.len()));
        let statement = WriteStatement {
            sql: "INSERT INTO agent_hand_over_briefs (session_id, switch_id, starts_at, body)
                  VALUES (?1, ?2, ?3, ?4)"
                .into(),
            bindings: StatementBindings::Positional(vec![
                session_id.to_string().into(),
                switch_id.as_str().to_owned().into(),
                i64::from(SafeInt::from_usize(start)).into(),
                text[start..end].to_owned().into(),
            ]),
            expected_row_count: Some(1),
        };
        start = end;
        Some(statement)
    })
}

/// Copies the pages of one inherited switch so the fork outlives its parent.
pub(crate) fn copy_hand_over_brief(
    parent: &SessionId,
    fork: &SessionId,
    switch_id: &SwitchId,
) -> WriteStatement {
    WriteStatement {
        sql: "INSERT INTO agent_hand_over_briefs (session_id, switch_id, starts_at, body)
              SELECT ?1, switch_id, starts_at, body FROM agent_hand_over_briefs
               WHERE session_id = ?2 AND switch_id = ?3"
            .into(),
        bindings: StatementBindings::Positional(vec![
            fork.to_string().into(),
            parent.to_string().into(),
            switch_id.as_str().to_owned().into(),
        ]),
        expected_row_count: None,
    }
}

/// Reads the page at or before a requested byte offset after the transcript has resolved the row.
pub(crate) fn read_hand_over_brief_page(
    reader: &Connection,
    session_id: &SessionId,
    switch_id: &SwitchId,
    offset: u64,
) -> rusqlite::Result<Option<(usize, String)>> {
    reader
        .prepare_cached(
            "SELECT starts_at, body FROM agent_hand_over_briefs
              WHERE session_id = ?1 AND switch_id = ?2 AND starts_at <= ?3
              ORDER BY starts_at DESC LIMIT 1",
        )?
        .query_row(
            params![
                session_id.text().as_str(),
                switch_id.as_str(),
                i64::try_from(offset).unwrap_or(i64::MAX),
            ],
            |row| {
                let start = usize::try_from(unsigned_integer_column(row, 0)?)
                    .expect("a brief's offset fits memory");
                Ok((start, row.get(1)?))
            },
        )
        .optional()
}
