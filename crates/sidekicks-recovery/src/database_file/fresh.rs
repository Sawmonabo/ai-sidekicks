//! Readies a repair's fresh file in the daemon's own SQLite shell, each step a child process a
//! stop ends at once, while the daemon goes on answering that it is repairing; on a file of several
//! gigabytes the full integrity check alone takes minutes. The recovered file must hold the
//! daemon's schema objects. Readying takes sessions with more readable events in the newest
//! backup when available, drops tables of lost rows, and marks sessions for a rebuild from their
//! events. SQLite checks integrity and foreign keys before the file can be published.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::Write as _;
use std::num::ParseIntError;
use std::path::Path;

use rusqlite::Connection;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::event_cursor::START_OF_LOG_POSITION;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::transfer::last_move;
use sidekicks_store::database::schema::DatabaseSchema;
use sidekicks_store::database::schema::recovery::ProjectionCursorState;
use sidekicks_store::database::statement::DATABASE_NOW_SQL;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::database_file::aside_copy::database_file_name;
use crate::database_file::check::SOUND_ROW;
use crate::database_file::restore::transfers::OWNER_CONFLICT;
use crate::database_file::sqlite_shell::{
    SqliteShell, SqliteShellRunError, SqliteShellScript, quote_sql_identifier, quote_sql_text,
};
use crate::database_file::store_folder;

// The default name SQLite's recovery uses for its table of unplaced rows.
const LOST_AND_FOUND_NAME: &str = "lost_and_found";

// The columns that identify an unchanged event. New positions and provenance belong
// to the repaired file, not the backup.
const STORED_EVENT_COLUMNS: &[&str] = &[
    "id",
    "session_id",
    "sequence",
    "occurred_at",
    "monotonic_ns",
    "category",
    "type",
    "actor",
    "payload",
    "correlation_id",
    "causation_id",
    "version",
    "content_payload",
    "run_id",
    "run_version",
    "turn_number",
    "join_key",
    "joins_sequence",
    "target_run_id",
    "tool_call_id",
    "patch_file_index",
    "patch_text_offset",
    "workflow_run_id",
];

const SNAPSHOT_COLUMNS: &str = "id, session_id, as_of_sequence, state_blob, created_at";

const CHECKPOINT_COLUMNS: &str =
    "id, session_id, checkpoint_type, as_of_sequence, state_blob, created_at";

// What every step that writes runs first: foreign keys checked as the daemon's connections check
// them.
const WRITING_STEP_PREAMBLE: &str = "PRAGMA foreign_keys = ON;\n";

// SQLite's catalog of objects a recovery can preserve.
const SELECT_SCHEMA_OBJECTS_SQL: &str = r"SELECT type AS object_type, name, tbl_name AS owner
  FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite\_%' ESCAPE '\';
";

// The most new cursors one statement writes.
const CURSOR_ROWS_PER_STATEMENT: usize = 500;

// What each step is doing, as a failure names it.
const TAKING_BACKUP_SESSIONS_STEP: &str = "taking sessions from the newest backup";
const READING_SCHEMA_STEP: &str = "reading the fresh file's schema";
const LISTING_CURSORLESS_STEP: &str = "listing the sessions the recovery left without a cursor";
const MARKING_STEP: &str = "dropping the lost rows and marking every session for a rebuild";
const CHECKING_INTEGRITY_STEP: &str = "checking the fresh file's integrity";

/// The fresh file a repair readies, the backup copy it may take sessions from, and the shell its
/// steps run in.
pub struct FreshFilePreparation<'a> {
    /// The daemon's SQLite shell.
    pub shell: &'a SqliteShell,
    /// The schema the fresh file must hold.
    pub schema: &'a DatabaseSchema,
    /// The fresh file the recovery wrote.
    pub fresh_path: &'a Path,
    /// A copy of the newest backup's database beside the file, or `None` with none.
    pub backup_copy_path: Option<&'a Path>,
}

/// Why the fresh file could not be readied, or [`FreshFileError::Stopped`] when a stop ended it.
#[derive(Debug, thiserror::Error)]
pub enum FreshFileError {
    /// A step's shell could not start or failed.
    #[error(transparent)]
    Shell(#[from] SqliteShellRunError),
    /// A stop ended a step, once its shell had exited.
    #[error("the fresh file's readying was stopped")]
    Stopped,
    /// A step's rows did not read.
    #[error("the SQLite shell's rows {step} do not read")]
    Rows {
        /// What the step was doing.
        step: &'static str,
        /// Why its rows did not read.
        #[source]
        source: serde_json::Error,
    },
    /// A step answered something other than the number it writes.
    #[error("the SQLite shell answered {answer:?} {step}")]
    Answer {
        /// What the step was doing.
        step: &'static str,
        /// What it answered.
        answer: String,
        /// Why it is no number.
        #[source]
        source: ParseIntError,
    },
    /// The expected schema could not be built or read.
    #[error("the expected schema could not be built or read")]
    Schema(#[source] rusqlite::Error),
    /// The blocking task building the expected schema ended before it finished.
    #[error("the task building the expected schema ended before it finished")]
    Interrupted(#[source] JoinError),
    /// A required schema object is missing or an unexpected trigger can act on a daemon table.
    #[error("the database {}", describe_schema_difference(.missing, .extra))]
    SchemaDiffers {
        /// Required objects that are missing or assigned to the wrong owner.
        missing: Vec<String>,
        /// Unexpected triggers on the daemon's tables or views.
        extra: Vec<String>,
    },
    /// SQLite found corruption or a broken foreign key in the fresh file.
    #[error("the recovered file fails its integrity check: {0}")]
    Integrity(String),
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct SchemaObject {
    object_type: String,
    name: String,
    owner: String,
}

#[derive(Deserialize)]
struct CursorlessSessionRow {
    session_id: String,
}

/// Takes each session the backup copy holds more readable events of from it, then readies the
/// fresh file, and answers how many sessions came from the backup. Fails with
/// [`FreshFileError::SchemaDiffers`] when required objects are missing or an unexpected trigger
/// is present, and [`FreshFileError::Integrity`] when SQLite reports damage. A stop ends the
/// current shell and returns [`FreshFileError::Stopped`].
pub async fn prepare_fresh_file(
    preparation: &FreshFilePreparation<'_>,
    stop: &CancellationToken,
) -> Result<u64, FreshFileError> {
    let schema = preparation.schema.clone();
    let expected = tokio::task::spawn_blocking(move || build_schema_objects(&schema))
        .await
        .map_err(FreshFileError::Interrupted)?
        .map_err(FreshFileError::Schema)?;
    let schema_rows = run_step(
        preparation,
        SELECT_SCHEMA_OBJECTS_SQL,
        read_only_json(READING_SCHEMA_STEP),
        stop,
    )
    .await?;
    let mut fresh: BTreeSet<_> = json_rows::<SchemaObject>(&schema_rows, READING_SCHEMA_STEP)?
        .into_iter()
        .collect();
    let mut lost_tables = Vec::new();
    fresh.retain(|object| {
        if object.object_type == "table" && is_lost_and_found_table(&object.name) {
            lost_tables.push(object.name.clone());
            false
        } else {
            true
        }
    });
    require_schema_objects(&expected, &fresh)?;
    let sessions_from_backup = match preparation.backup_copy_path {
        Some(backup_copy_path) => {
            take_richer_sessions_from_backup(preparation, backup_copy_path, stop).await?
        }
        None => 0,
    };
    drop_lost_tables_and_mark_stale(preparation, &lost_tables, stop).await?;
    refuse_failed_integrity(preparation, stop).await?;
    Ok(sessions_from_backup)
}

/// Logs why the newest backup could not be read and was passed over.
pub(crate) fn log_passed_over_backup(error: &(dyn Error + 'static)) {
    warn!(
        error,
        "the newest backup could not be read and was passed over"
    );
}

// A backup whose required rows cannot be read is passed over. Its writes roll back on failure.
async fn take_richer_sessions_from_backup(
    preparation: &FreshFilePreparation<'_>,
    backup_copy_path: &Path,
    stop: &CancellationToken,
) -> Result<u64, FreshFileError> {
    let copy_name = match database_file_name(backup_copy_path) {
        Ok(copy_name) => copy_name,
        Err(error) => {
            log_passed_over_backup(&error);
            return Ok(0);
        }
    };
    // The shell runs in the copy's folder and attaches the copy by its bare name, which is UTF-8,
    // so a folder whose name is not reaches the shell only as its working folder. The `database
    // shell` mode must keep the working folder its parent gives it, or the name resolves elsewhere.
    let script = format!(
        "{WRITING_STEP_PREAMBLE}ATTACH DATABASE {} AS backup;\n{}",
        quote_sql_text(copy_name),
        take_richer_sessions_sql()
    );
    let taken = run_step(
        preparation,
        &script,
        SqliteShellScript {
            step: TAKING_BACKUP_SESSIONS_STEP,
            is_read_only: false,
            is_json: false,
            working_folder: Some(store_folder(backup_copy_path)),
        },
        stop,
    )
    .await
    .and_then(|output| last_line_count(&output, TAKING_BACKUP_SESSIONS_STEP));
    match taken {
        Ok(count) => Ok(count),
        Err(FreshFileError::Stopped) => Err(FreshFileError::Stopped),
        Err(error) => {
            log_passed_over_backup(&error);
            Ok(0)
        }
    }
}

// Keep matching events in place. Their rowids are trigger positions, and deleting
// one would also delete its pending delivery. Only new or differing rows are copied.
fn take_richer_sessions_sql() -> String {
    let columns = STORED_EVENT_COLUMNS.join(", ");
    let results = SessionEventType::WorkflowResultsPosted.as_str();
    let same_envelope = STORED_EVENT_COLUMNS
        .iter()
        .copied()
        .filter(|column| *column != "payload")
        .map(|column| format!("stored.{column} IS saved.{column}"))
        .collect::<Vec<_>>()
        .join(" AND ");
    format!(
        "CREATE TEMP TABLE richer_sessions AS
  SELECT backup_counts.session_id AS session_id
    FROM (SELECT session_id, COUNT(*) FILTER (WHERE json_valid(payload)) AS readable
            FROM backup.session_events GROUP BY session_id) AS backup_counts
    LEFT JOIN (SELECT session_id, COUNT(*) FILTER (WHERE json_valid(payload)) AS readable
                 FROM main.session_events GROUP BY session_id) AS fresh_counts
      ON fresh_counts.session_id = backup_counts.session_id
   WHERE backup_counts.readable > COALESCE(fresh_counts.readable, 0)
     AND NOT EXISTS (SELECT 1 FROM main.session_frozen WHERE session_id=backup_counts.session_id)
     AND NOT EXISTS (SELECT 1 FROM backup.session_frozen WHERE session_id=backup_counts.session_id)
     AND (SELECT transfer_id FROM main.session_owners WHERE session_id=backup_counts.session_id)
      IS (SELECT transfer_id FROM backup.session_owners WHERE session_id=backup_counts.session_id);
BEGIN;
DELETE FROM main.session_snapshots
  WHERE session_id IN (SELECT session_id FROM temp.richer_sessions);
DELETE FROM main.recovery_checkpoints
  WHERE session_id IN (SELECT session_id FROM temp.richer_sessions);
-- Repair a still-pending original in place. Deleting it would cascade to its note and
-- lose its delivery order. The backup alone never establishes a pending delivery.
UPDATE main.session_events AS stored SET payload = saved.payload
  FROM backup.session_events AS saved
 WHERE stored.session_id IN (SELECT session_id FROM temp.richer_sessions)
   AND stored.type = '{results}' AND stored.causation_id IS NULL
   AND stored.historical = 0 AND saved.historical = 0
   AND NOT json_valid(stored.payload) AND json_valid(saved.payload)
   AND {same_envelope}
   AND EXISTS (
     SELECT 1 FROM main.session_delivery_notes AS pending
      WHERE pending.workflow_event_id = stored.id AND pending.session_id = stored.session_id);
DELETE FROM main.session_events AS stored
  WHERE stored.session_id IN (SELECT session_id FROM temp.richer_sessions)
    AND NOT EXISTS (
      SELECT 1 FROM backup.session_events saved
       WHERE {same_envelope} AND stored.payload IS saved.payload
         AND stored.historical = saved.historical);
DELETE FROM main.session_delivery_notes
  WHERE workflow_event_id IS NOT NULL
    AND session_id IN (SELECT session_id FROM temp.richer_sessions)
    AND NOT EXISTS (
      SELECT 1 FROM main.session_events stored
       WHERE stored.id = session_delivery_notes.workflow_event_id
         AND stored.session_id = session_delivery_notes.session_id AND stored.historical = 0);
INSERT INTO main.session_events ({columns}, historical)
  SELECT {columns}, 1 FROM backup.session_events saved
   WHERE saved.session_id IN (SELECT session_id FROM temp.richer_sessions)
     AND NOT EXISTS (
       SELECT 1 FROM main.session_events stored
        WHERE stored.id = saved.id AND stored.session_id = saved.session_id)
   ORDER BY saved.session_id, saved.sequence;
INSERT INTO main.session_snapshots ({SNAPSHOT_COLUMNS})
  SELECT {SNAPSHOT_COLUMNS} FROM backup.session_snapshots
   WHERE session_id IN (SELECT session_id FROM temp.richer_sessions);
INSERT INTO main.recovery_checkpoints ({CHECKPOINT_COLUMNS})
  SELECT {CHECKPOINT_COLUMNS} FROM backup.recovery_checkpoints
   WHERE session_id IN (SELECT session_id FROM temp.richer_sessions);
COMMIT;
SELECT COUNT(*) FROM temp.richer_sessions;
"
    )
}

// To avoid collisions, SQLite tries suffixes from `_0` to `_999` after the default name.
fn is_lost_and_found_table(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix(LOST_AND_FOUND_NAME) else {
        return false;
    };
    matches!(
        suffix.as_bytes(),
        [] | [b'_', b'0'..=b'9']
            | [b'_', b'1'..=b'9', b'0'..=b'9']
            | [b'_', b'1'..=b'9', b'0'..=b'9', b'0'..=b'9']
    )
}

fn require_schema_objects(
    expected: &BTreeSet<SchemaObject>,
    found: &BTreeSet<SchemaObject>,
) -> Result<(), FreshFileError> {
    let named = |object: &SchemaObject| format!("{} {}", object.object_type, object.name);
    let missing: Vec<_> = expected.difference(found).map(named).collect();
    let daemon_relations: BTreeSet<_> = expected
        .iter()
        .filter(|object| matches!(object.object_type.as_str(), "table" | "view"))
        .map(|object| object.name.as_str())
        .collect();
    let extra: Vec<_> = found
        .difference(expected)
        .filter(|object| {
            object.object_type == "trigger" && daemon_relations.contains(object.owner.as_str())
        })
        .map(named)
        .collect();
    if missing.is_empty() && extra.is_empty() {
        Ok(())
    } else {
        Err(FreshFileError::SchemaDiffers { missing, extra })
    }
}

fn build_schema_objects(schema: &DatabaseSchema) -> rusqlite::Result<BTreeSet<SchemaObject>> {
    let built = Connection::open_in_memory()?;
    built.execute_batch(schema.sql())?;
    let mut statement = built.prepare(SELECT_SCHEMA_OBJECTS_SQL)?;
    statement
        .query_map([], |row| {
            Ok(SchemaObject {
                object_type: row.get(0)?,
                name: row.get(1)?,
                owner: row.get(2)?,
            })
        })?
        .collect()
}

// Drops the recovery's tables of unplaced rows and marks every session with events for a rebuild.
// A retained cursor goes stale, and a missing cursor is written stale, in the same transaction.
async fn drop_lost_tables_and_mark_stale(
    preparation: &FreshFilePreparation<'_>,
    lost_tables: &[String],
    stop: &CancellationToken,
) -> Result<(), FreshFileError> {
    let cursorless_sessions: Vec<String> = json_rows::<CursorlessSessionRow>(
        &run_step(
            preparation,
            "SELECT DISTINCT session_id FROM session_events
  WHERE NOT EXISTS (SELECT 1 FROM projection_cursors
                     WHERE projection_cursors.session_id = session_events.session_id);
",
            read_only_json(LISTING_CURSORLESS_STEP),
            stop,
        )
        .await?,
        LISTING_CURSORLESS_STEP,
    )?
    .into_iter()
    .map(|row| row.session_id)
    .collect();
    let mut script = format!("{WRITING_STEP_PREAMBLE}BEGIN;\n");
    for table in lost_tables {
        writeln!(
            script,
            "SELECT COUNT(*) FROM {};",
            quote_sql_identifier(table)
        )
        .expect("a String takes every write");
    }
    for table in lost_tables {
        writeln!(script, "DROP TABLE {};", quote_sql_identifier(table))
            .expect("a String takes every write");
    }
    let stale = <&str>::from(ProjectionCursorState::Stale);
    writeln!(
        script,
        "UPDATE projection_cursors
  SET state = '{stale}', updated_at = {DATABASE_NOW_SQL}
  WHERE EXISTS (SELECT 1 FROM session_events
                 WHERE session_events.session_id = projection_cursors.session_id);"
    )
    .expect("a String takes every write");
    for sessions in cursorless_sessions.chunks(CURSOR_ROWS_PER_STATEMENT) {
        let rows: Vec<String> = sessions
            .iter()
            .map(|session_id| {
                format!(
                    "({}, {}, {START_OF_LOG_POSITION}, '{stale}', {DATABASE_NOW_SQL})",
                    quote_sql_text(&mint_uuid_v7().to_string()),
                    quote_sql_text(session_id)
                )
            })
            .collect();
        writeln!(
            script,
            "INSERT INTO projection_cursors (id, session_id, last_sequence, state, updated_at)
  VALUES {};",
            rows.join(", ")
        )
        .expect("a String takes every write");
    }
    script.push_str("COMMIT;\n");
    let output = run_step(
        preparation,
        &script,
        SqliteShellScript {
            step: MARKING_STEP,
            is_read_only: false,
            is_json: false,
            working_folder: None,
        },
        stop,
    )
    .await?;
    for (table, count) in lost_tables.iter().zip(output.lines()) {
        let rows: u64 = count
            .trim()
            .parse()
            .map_err(|source| FreshFileError::Answer {
                step: MARKING_STEP,
                answer: count.to_owned(),
                source,
            })?;
        info!(
            table = table.as_str(),
            rows, "the recovery found rows it could place in no table; they stay in the copy aside"
        );
    }
    Ok(())
}

async fn refuse_failed_integrity(
    preparation: &FreshFilePreparation<'_>,
    stop: &CancellationToken,
) -> Result<(), FreshFileError> {
    let data = store_folder(preparation.fresh_path).to_owned();
    let marker = tokio::task::spawn_blocking(move || last_move(&RemovalRoot::open(&data)?))
        .await
        .map_err(FreshFileError::Interrupted)?
        .map_err(|error| FreshFileError::Integrity(error.to_string()))?;
    let mut script = format!(
        r#"PRAGMA integrity_check;
SELECT printf('foreign key %d on %s (rowid %s) has no parent in %s',
              fkid, "table", quote(rowid), parent)
  FROM pragma_foreign_key_check LIMIT 1;
SELECT 'Session ownership records are incomplete' WHERE {OWNER_CONFLICT};
"#
    );
    // Recovery uses this installation's own staging and may resume a pending move.
    if let Some(id) = marker {
        writeln!(
            script,
            "SELECT 'The last session move is missing' WHERE NOT EXISTS (
            SELECT 1 FROM session_transfers WHERE id={} AND mode='move' AND incoming=0
            AND phase IN ('checking','opening','complete','canceled','failed'));",
            quote_sql_text(&id.to_string())
        )
        .expect("writing SQL to a string");
    }
    let output = run_step(
        preparation,
        &script,
        SqliteShellScript {
            step: CHECKING_INTEGRITY_STEP,
            is_read_only: true,
            is_json: false,
            working_folder: None,
        },
        stop,
    )
    .await?;
    let lines: Vec<&str> = output.trim().lines().collect();
    if lines == [SOUND_ROW] {
        Ok(())
    } else {
        Err(FreshFileError::Integrity(lines.join("; ")))
    }
}

// Runs `script` on the fresh file; a failure once `stop` fired is the stop.
async fn run_step(
    preparation: &FreshFilePreparation<'_>,
    script: &str,
    options: SqliteShellScript<'_>,
    stop: &CancellationToken,
) -> Result<String, FreshFileError> {
    preparation
        .shell
        .run_script(preparation.fresh_path, script, options, stop)
        .await
        .map_err(|error| step_failure(error, stop))
}

fn step_failure(error: SqliteShellRunError, stop: &CancellationToken) -> FreshFileError {
    if stop.is_cancelled() {
        FreshFileError::Stopped
    } else {
        FreshFileError::Shell(error)
    }
}

fn read_only_json(step: &'static str) -> SqliteShellScript<'static> {
    SqliteShellScript {
        step,
        is_read_only: true,
        is_json: true,
        working_folder: None,
    }
}

// The shell writes nothing in its JSON form for a query that answers no row.
fn json_rows<Row: DeserializeOwned>(
    output: &str,
    step: &'static str,
) -> Result<Vec<Row>, FreshFileError> {
    if output.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_slice(output.as_bytes())
        .map_err(|source| FreshFileError::Rows { step, source })
}

// The count a step writes on its last line.
fn last_line_count(output: &str, step: &'static str) -> Result<u64, FreshFileError> {
    let answer = output.trim().lines().last().unwrap_or_default();
    answer.parse().map_err(|source| FreshFileError::Answer {
        step,
        answer: answer.to_owned(),
        source,
    })
}

// Names missing required objects and unexpected triggers.
fn describe_schema_difference(missing: &[String], extra: &[String]) -> String {
    let lacks = (!missing.is_empty()).then(|| format!("lacks {}", missing.join(", ")));
    let holds = (!extra.is_empty()).then(|| format!("has unexpected {}", extra.join(", ")));
    [lacks, holds]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" and ")
}
