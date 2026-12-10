//! The record a session's start takes of a repository's git folder, kept in the daemon's store so
//! a crash after it still has it: for every leftover name, whether anything was there and its
//! kind, size and identity. One record per common git folder, its first write winning, so a later
//! session never records an earlier one's leftovers as the person's; the sweep forgets it once it
//! has removed what it may.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use rusqlite::types::Value;
use rusqlite::{Connection, Row};
use sidekicks_platforms::EntryIdentity;
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::sql_list::sql_list_of_every;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, text_column, unsigned_integer_column,
};

use crate::git_folder::leftovers::{EntryFacts, EntryKind, RecordedEntry};

const INSERT_ENTRY_SQL: &str = "
  INSERT INTO git_folder_start_records (git_common_folder, path, kind, size, identity)
  VALUES (@git_common_folder, @path, @kind, @size, @identity)
  ON CONFLICT (git_common_folder, path) DO NOTHING";

const DELETE_RECORD_SQL: &str = "
  DELETE FROM git_folder_start_records WHERE git_common_folder = @git_common_folder";

const SELECT_RECORD_SQL: &str = "
  SELECT path, kind, size, identity
    FROM git_folder_start_records
   WHERE git_common_folder = ?1";

const SELECT_FOLDERS_SQL: &str = "
  SELECT DISTINCT git_common_folder FROM git_folder_start_records";

/// The start records' table, `git_folder_start_records`, which the provider crate's schema
/// registers beside the provider drivers' own part.
pub fn schema_part() -> SchemaPart {
    SchemaPart::new("git_folder_start_records", start_records_schema_sql())
}

/// The write that records `entry` in the record of `git_common_folder`, changing nothing where that
/// record already holds the name.
pub fn record_start_entry(git_common_folder: &Path, entry: &RecordedEntry) -> WriteStatement {
    let facts = entry.facts_at_start.as_ref();
    let kind = facts.map(|facts| Value::from(<&'static str>::from(facts.kind).to_owned()));
    let size = facts.map(|facts| {
        Value::from(i64::try_from(facts.size).expect("no file system holds a file of 2^63 bytes"))
    });
    let identity = facts.map(|facts| Value::from(facts.identity.to_string()));
    WriteStatement {
        sql: Cow::Borrowed(INSERT_ENTRY_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@git_common_folder", &git_common_folder.to_string_lossy()),
            text_binding("@path", &entry.path.to_string_lossy()),
            (Cow::Borrowed("@kind"), kind.unwrap_or(Value::Null)),
            (Cow::Borrowed("@size"), size.unwrap_or(Value::Null)),
            (Cow::Borrowed("@identity"), identity.unwrap_or(Value::Null)),
        ]),
        expected_row_count: None,
    }
}

/// The write that forgets the record of `git_common_folder`; a folder with none changes nothing.
pub fn forget_start_record(git_common_folder: &Path) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_RECORD_SQL),
        bindings: StatementBindings::Named(vec![text_binding(
            "@git_common_folder",
            &git_common_folder.to_string_lossy(),
        )]),
        expected_row_count: None,
    }
}

/// Every name the record of `git_common_folder` holds, in no set order; empty where it has none.
/// Fails when the read fails or a stored value does not read as its type.
pub fn read_start_record(
    connection: &Connection,
    git_common_folder: &Path,
) -> rusqlite::Result<Vec<RecordedEntry>> {
    connection
        .prepare(SELECT_RECORD_SQL)?
        .query_map([git_common_folder.to_string_lossy()], entry_of_row)?
        .collect()
}

/// Every common git folder a record is kept for. Fails when the read fails.
pub fn read_recorded_git_folders(connection: &Connection) -> rusqlite::Result<Vec<PathBuf>> {
    connection
        .prepare(SELECT_FOLDERS_SQL)?
        .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?
        .collect()
}

// One stored name: its path and, where something was there, its kind, size and identity.
fn entry_of_row(row: &Row<'_>) -> rusqlite::Result<RecordedEntry> {
    let path = PathBuf::from(row.get::<_, String>(0)?);
    let Some(kind) = optional_text_column(row, 1, closed_word::<EntryKind>)? else {
        return Ok(RecordedEntry {
            path,
            facts_at_start: None,
        });
    };
    let size = unsigned_integer_column(row, 2)?;
    let identity = text_column(row, 3, |text| text.parse::<EntryIdentity>())?;
    Ok(RecordedEntry {
        path,
        facts_at_start: Some(EntryFacts {
            kind,
            size,
            identity,
        }),
    })
}

fn start_records_schema_sql() -> String {
    let kinds = sql_list_of_every::<EntryKind>();
    format!(
        "
-- ---------------------------------------------------------------------------
-- Git folder start records: one row per leftover name per common git folder.
-- ---------------------------------------------------------------------------
-- kind, size and identity are NULL together, where nothing was at the name when the record was
-- taken; identity is the entry's `<volume>:<file>` text.
CREATE TABLE git_folder_start_records (
  git_common_folder  TEXT NOT NULL,
  path               TEXT NOT NULL,
  kind               TEXT CHECK(kind IS NULL OR kind IN ({kinds})),
  size               INTEGER CHECK(size IS NULL OR size >= 0),
  identity           TEXT,
  CHECK((kind IS NULL) = (size IS NULL) AND (kind IS NULL) = (identity IS NULL)),
  PRIMARY KEY (git_common_folder, path)
) STRICT, WITHOUT ROWID;
"
    )
}
