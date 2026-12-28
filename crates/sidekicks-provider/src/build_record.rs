//! Each installation's latest release, recorded once. A checked upgrade replaces an offer
//! for that release in place. Only a verified change retires on a timer.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::{Connection, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_store::database::writer::{CommitHook, DatabaseWriter, WriteError};

use crate::installation::driver_reports_native;
use crate::left_conversations::StoredProviderIdInvalidError;

// A provider-wide probe may not take over a checked installation. Repeat the
// condition for both writes in case the first check committed after the read.
macro_rules! selected_command {
    () => {
        concat!(" (@command_path <> '' OR ", driver_reports_native!(), ") ")
    };
}

// Include retired rows so a repeat does not resurface them.
const NEEDS_RECORDING_SQL: &str = concat!(
    "SELECT ",
    selected_command!(),
    " AND NOT EXISTS (
       SELECT 1 FROM provider_builds
        WHERE provider_name = @provider_name AND place = coalesce(@place, '')
          AND command_path = @command_path AND version = @version
          AND (from_version IS NOT NULL OR @from_version IS NULL))"
);

const DELETE_EARLIER_BUILDS_SQL: &str = concat!(
    "DELETE FROM provider_builds
      WHERE provider_name = @provider_name AND place = coalesce(@place, '')
        AND (command_path <> @command_path OR version <> @version) AND ",
    selected_command!()
);

const UPSERT_BUILD_SQL: &str = concat!(
    "INSERT INTO provider_builds
       (provider_name, place, command_path, version, from_version, recorded_at)
     SELECT @provider_name, coalesce(@place, ''), @command_path, @version, @from_version, @recorded_at
      WHERE ", selected_command!(), "
     ON CONFLICT (provider_name, place, command_path, version)
       DO UPDATE SET from_version = excluded.from_version,
                     recorded_at  = excluded.recorded_at,
                     retired_at   = NULL
        WHERE provider_builds.from_version IS NULL AND excluded.from_version IS NOT NULL"
);

const SELECT_LISTED_BUILDS_SQL: &str = "
  SELECT provider_name, version, from_version, recorded_at, nullif(place, ''), command_path
    FROM provider_builds
   WHERE retired_at IS NULL
   ORDER BY recorded_at DESC, provider_name, place";

const SELECT_RETIREMENT_DUE_SQL: &str = "
  SELECT EXISTS (
    SELECT 1
      FROM provider_builds
     WHERE retired_at IS NULL AND from_version IS NOT NULL AND recorded_at < ?)";

// Only an `installed` line retires on a timer.
const RETIRE_BUILDS_SQL: &str = "
  UPDATE provider_builds
     SET retired_at = @retired_at
   WHERE retired_at IS NULL AND from_version IS NOT NULL AND recorded_at < @before";

/// The record's readers, which live above this crate, so the daemon supplies them: told of each
/// write to the record by statements carried in that write, and of a recorded build once its write
/// committed.
pub trait BuildRecordReaders: Send + Sync {
    /// The statements each write to the record carries, so its readers read it again.
    fn change_statements(&self) -> Vec<WriteStatement>;

    /// Told once a write that recorded a build committed.
    fn build_recorded(&self);
}

/// One build of a provider in the record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedProviderBuild {
    /// The provider.
    pub provider: ProviderId,
    /// A guest, absent for the native command.
    pub place: Option<Place>,
    /// The selected command, stable across replacements of its target.
    /// Empty only for the driver's report before the first place check.
    pub command_path: String,
    /// The build, as the provider's command printed its version.
    pub version: String,
    /// The build the command moved from, as printed; `None` for a build only available.
    pub from_version: Option<String>,
    /// When the build was recorded.
    pub recorded_at: WireInstant,
}

impl RecordedProviderBuild {
    /// Whether this observation changes the record. Read under the same command lock as the write.
    pub fn needs_recording(&self, connection: &Connection) -> rusqlite::Result<bool> {
        connection.prepare_cached(NEEDS_RECORDING_SQL)?.query_row(
            named_params! {
                "@provider_name": self.provider.as_str(),
                "@place": place_value(self.place.as_ref()),
                "@command_path": &self.command_path,
                "@version": &self.version,
                "@from_version": self.from_version.as_deref(),
            },
            |row| row.get(0),
        )
    }
}

/// The statements to include when a build is new or an available one is now installed.
pub(crate) fn record_statements(
    build: &RecordedProviderBuild,
    change_statements: Vec<WriteStatement>,
) -> Vec<WriteStatement> {
    let mut statements = change_statements;
    statements.push(WriteStatement {
        sql: Cow::Borrowed(DELETE_EARLIER_BUILDS_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider_name", build.provider.as_str()),
            (Cow::Borrowed("@place"), place_value(build.place.as_ref())),
            text_binding("@command_path", &build.command_path),
            text_binding("@version", &build.version),
        ]),
        expected_row_count: None,
    });
    statements.push(WriteStatement {
        sql: Cow::Borrowed(UPSERT_BUILD_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider_name", build.provider.as_str()),
            (Cow::Borrowed("@place"), place_value(build.place.as_ref())),
            text_binding("@command_path", &build.command_path),
            text_binding("@version", &build.version),
            nullable_text_binding("@from_version", build.from_version.as_deref()),
            text_binding("@recorded_at", build.recorded_at.as_str()),
        ]),
        expected_row_count: None,
    });
    statements
}

/// The change a command or release check makes to the listed builds.
pub enum BuildChange {
    /// A new offer or a verified move.
    Record(RecordedProviderBuild),
    /// A check ruled out a previous offer. Leave verified moves untouched.
    Withdraw(ProviderId, Option<Place>),
}

fn withdraw_offer(provider: &ProviderId, place: Option<&Place>) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "DELETE FROM provider_builds WHERE provider_name = @provider_name
            AND place = coalesce(@place, '') AND from_version IS NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider_name", provider.as_str()),
            (Cow::Borrowed("@place"), place_value(place)),
        ]),
        expected_row_count: None,
    }
}

/// Commit the observation, any change to the record and the projection revision together.
/// The hook still runs if the caller stops waiting for the result.
pub async fn write_observation(
    writer: &DatabaseWriter,
    readers: &Arc<dyn BuildRecordReaders>,
    mut statements: Vec<WriteStatement>,
    change: Option<BuildChange>,
) -> Result<(), WriteError> {
    if let Some(change) = change {
        match change {
            BuildChange::Record(build) => {
                statements.extend(record_statements(&build, readers.change_statements()));
            }
            BuildChange::Withdraw(provider, place) => {
                statements.push(withdraw_offer(&provider, place.as_ref()));
                statements.extend(readers.change_statements());
            }
        }
        let readers = Arc::clone(readers);
        let hook: CommitHook = Box::new(move |_sequences: &[SafeInt<0>]| readers.build_recorded());
        writer.write_then(statements, hook).await?;
    } else if !statements.is_empty() {
        writer.write(statements).await?;
    }
    Ok(())
}

/// Every build the record still lists, the newest recorded first. Fails when the read fails or a
/// stored provider id or instant does not read as its type.
pub fn listed_builds(connection: &Connection) -> rusqlite::Result<Vec<RecordedProviderBuild>> {
    connection
        .prepare_cached(SELECT_LISTED_BUILDS_SQL)?
        .query_map([], |row| {
            Ok(RecordedProviderBuild {
                provider: text_column(row, 0, |text| {
                    ProviderId::new(text).ok_or(StoredProviderIdInvalidError)
                })?,
                version: row.get(1)?,
                from_version: row.get(2)?,
                recorded_at: text_column(row, 3, WireInstant::try_from)?,
                place: place_column(row, 4)?,
                command_path: row.get(5)?,
            })
        })?
        .collect()
}

/// Whether any listed `installed` build was recorded before `before`, so a retirement would change
/// the list. Fails when the read fails.
pub fn is_retirement_due(connection: &Connection, before: &WireInstant) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(SELECT_RETIREMENT_DUE_SQL)?
        .query_row([before.as_str()], |row| row.get(0))
}

/// The write that retires, at `at`, every listed `installed` build recorded before `before`; an
/// `available` build is never retired by it.
pub fn retirement_statements(before: &WireInstant, at: &WireInstant) -> Vec<WriteStatement> {
    vec![WriteStatement {
        sql: Cow::Borrowed(RETIRE_BUILDS_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@retired_at", at.as_str()),
            text_binding("@before", before.as_str()),
        ]),
        expected_row_count: None,
    }]
}
