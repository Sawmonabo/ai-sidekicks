//! Each provider's command in each place it runs: its reading there, what the last check of the
//! command found, the command's execution identity, update policy and the
//! latest-version marker's last answer. One row per provider per place, written by the place's
//! first check; a computer with one place keys its row by `''`, and a place with no row has not
//! been checked yet.

use std::borrow::Cow;
use std::path::PathBuf;

use rusqlite::types::{Type, Value};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::{Map, Value as JsonValue};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::install::ProviderInstallUpdateProgress;
use sidekicks_contracts::provider::settings::{
    ProviderInstallation, ProviderInstallationState, ProviderVersion,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::schema::SchemaPart;
use sidekicks_store::database::sql_list::sql_list_of_every;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, optional_text_column, place_column, text_column,
};

use crate::cloud::CloudCommands;
use crate::driver::schema::printed_version_bound;

mod command;
mod kind;
pub use kind::{PackageCommand, ReadUpdate, UpdatePolicy, UpdateReading, UpdateSource};
mod places;
mod watch;
pub use command::{
    CheckedBuild, InstallOutcome, UpdateGuard, UpdateLaunch, installation_environment, read_build,
    run_installer,
};
pub use places::{
    command_override, import_places, native_installation, preferred_distribution, same_place,
};
pub use watch::CommandWatch;

/// The longest latest-version marker `ETag` a reading keeps, in code points.
pub const MARKER_ETAG_MAX_LEN: usize = 1024;

// A new command cannot inherit a different installation's marker.
const UPSERT_CHECK_SQL: &str = "
  INSERT INTO provider_place_readings (
    provider_name, place, installation_state, raw_version, parsed_version, latest_version,
    resolved_path, execution, checked_at, command_path, marker_source, can_update, cloud_commands)
  VALUES (
    @provider_name, coalesce(@place, ''), @installation_state, @raw_version, @parsed_version,
    @latest_version, @resolved_path, @execution, @checked_at, @command_path, @marker_source,
    @can_update, @cloud_commands)
  ON CONFLICT (provider_name, place)
    DO UPDATE SET installation_state  = excluded.installation_state,
                  can_update          = excluded.can_update,
                  raw_version         = excluded.raw_version,
                  parsed_version      = excluded.parsed_version,
                  latest_version      = excluded.latest_version,
                  (marker_etag, marker_build) =
                      (SELECT marker_etag, marker_build
                        WHERE excluded.command_path IS NULL
                           OR (command_path = excluded.command_path
                               AND marker_source = excluded.marker_source)),
                  marker_source       = coalesce(excluded.marker_source, marker_source),
                  command_path        = excluded.command_path,
                  resolved_path       = excluded.resolved_path,
                  execution           = excluded.execution,
                  cloud_commands      = excluded.cloud_commands,
                  checked_at          = excluded.checked_at";

const UPDATE_MARKER_SQL: &str = "
  UPDATE provider_place_readings
     SET marker_etag = @marker_etag, marker_build = @marker_build
   WHERE provider_name = @provider_name AND place = coalesce(@place, '')";

const DELETE_PLACE_SQL: &str = "
  DELETE FROM provider_place_readings
   WHERE provider_name = @provider_name AND place = coalesce(@place, '')";

const SELECT_READINGS_SQL: &str = "
  SELECT nullif(place, ''), installation_state, raw_version, parsed_version, latest_version,
         resolved_path, execution, checked_at, marker_etag, marker_build, command_path,
         marker_source, can_update, cloud_commands
    FROM provider_place_readings
   WHERE provider_name = ?1";

const SELECT_READING_SQL: &str = "
  SELECT nullif(place, ''), installation_state, raw_version, parsed_version, latest_version,
         resolved_path, execution, checked_at, marker_etag, marker_build, command_path,
         marker_source, can_update, cloud_commands
    FROM provider_place_readings
   WHERE provider_name = ?1 AND place = coalesce(?2, '')";

/// A latest-version marker's `ETag`, as sent: not blank, no NUL, within [`MARKER_ETAG_MAX_LEN`].
pub type MarkerEtag = FreeFormText<MARKER_ETAG_MAX_LEN>;

/// The selected command and the executable chain verified at its last check.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CommandTarget {
    /// The selected command before following a link to a particular release.
    pub command_path: PathBuf,
    /// The command's real path, every link resolved.
    pub resolved_path: PathBuf,
    /// A fingerprint of the resolved launcher, scripts, runtime and effective binary.
    pub execution: [u8; 32],
}

/// The latest-version marker's last answer: the `ETag` it sent, which the next check sends as
/// `If-None-Match`, and the build it named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkerAnswer {
    /// The answer's `ETag`, as sent.
    pub etag: MarkerEtag,
    /// The build the marker named, as printed.
    pub build: ProviderVersion,
}

/// One provider's stored reading in one place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPlaceReading {
    /// The provider.
    pub provider: ProviderId,
    /// The place; `None` on a computer with one place.
    pub place: Option<Place>,
    /// What the last check found.
    pub installation: ProviderInstallation,
    /// The file the command resolved to; `None` unless installed.
    pub target: Option<CommandTarget>,
    /// Commands verified for this exact installation. None if help was inconclusive.
    pub cloud_commands: Option<CloudCommands>,
    /// When the place was last checked.
    pub checked_at: WireInstant,
    /// The marker's last answer; `None` until it answered once.
    pub marker: Option<MarkerAnswer>,
    /// The release source whose `ETag` and available version can be reused.
    pub marker_source: Option<String>,
}

/// The help result from a previous check in this place, reusable only for the same build.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct CheckedCloud {
    target: CommandTarget,
    version: Option<ProviderVersion>,
    commands: Option<CloudCommands>,
}

impl StoredPlaceReading {
    /// A failed help read can be retried on an explicit check, never on a passive refresh.
    pub fn checked_cloud(self, explicit: bool) -> Option<CheckedCloud> {
        let ProviderInstallation::Installed { raw_version, .. } = self.installation else {
            return None;
        };
        if explicit && self.cloud_commands.is_none() {
            return None;
        }
        Some(CheckedCloud {
            target: self.target?,
            version: raw_version,
            commands: self.cloud_commands,
        })
    }
}

// An installation as its stored columns: the arm's tag and the versions it carries.
struct InstallationColumns {
    state: String,
    can_update: Option<bool>,
    raw_version: Option<String>,
    parsed_version: Option<String>,
    latest_version: Option<String>,
}

/// The readings table, `provider_place_readings`, which the provider crate's schema registers
/// beside the provider drivers' own part.
pub fn schema_part() -> SchemaPart {
    SchemaPart::new("provider_place_readings", readings_schema_sql())
}

impl InstallationColumns {
    // Read through the contract's own serialization, so the stored words are its spelling.
    fn of(installation: &ProviderInstallation) -> Self {
        let value = serde_json::to_value(installation).expect("an installation serializes to JSON");
        let member = |name: &str| {
            value
                .get(name)
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        };
        Self {
            state: member("state").expect("an installation carries its tag"),
            can_update: value.get("canUpdate").and_then(JsonValue::as_bool),
            raw_version: member("rawVersion"),
            parsed_version: member("parsedVersion"),
            latest_version: member("latestVersion"),
        }
    }

    // The installation these columns hold, read through the contract; an absent version stays
    // absent, as the contract reads it.
    fn into_installation(self) -> Result<ProviderInstallation, serde_json::Error> {
        let mut members = Map::new();
        members.insert("state".to_owned(), JsonValue::String(self.state));
        if let Some(can_update) = self.can_update {
            members.insert("canUpdate".to_owned(), JsonValue::Bool(can_update));
        }
        for (name, version) in [
            ("rawVersion", self.raw_version),
            ("parsedVersion", self.parsed_version),
            ("latestVersion", self.latest_version),
        ] {
            if let Some(version) = version {
                members.insert(name.to_owned(), JsonValue::String(version));
            }
        }
        serde_json::from_value(JsonValue::Object(members))
    }
}

/// The write that records a check of `provider` in `place`: `installation`, the file the command
/// resolved to (present exactly when installed, or the table's check refuses the write) and
/// `checked_at`. A newly selected command clears the previous one's marker.
pub fn record_check(
    provider: &ProviderId,
    place: Option<&Place>,
    installation: &ProviderInstallation,
    target: Option<&CommandTarget>,
    cloud_commands: Option<CloudCommands>,
    marker_source: Option<&str>,
    checked_at: &WireInstant,
) -> WriteStatement {
    let columns = InstallationColumns::of(installation);
    WriteStatement {
        sql: Cow::Borrowed(UPSERT_CHECK_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider_name", provider.as_str()),
            (Cow::Borrowed("@place"), place_value(place)),
            text_binding("@installation_state", &columns.state),
            (
                Cow::Borrowed("@can_update"),
                Value::from(columns.can_update),
            ),
            nullable_text_binding("@raw_version", columns.raw_version.as_deref()),
            nullable_text_binding("@parsed_version", columns.parsed_version.as_deref()),
            nullable_text_binding("@latest_version", columns.latest_version.as_deref()),
            nullable_text_binding(
                "@command_path",
                target
                    .map(|target| target.command_path.to_string_lossy())
                    .as_deref(),
            ),
            nullable_text_binding(
                "@resolved_path",
                target
                    .map(|target| target.resolved_path.to_string_lossy())
                    .as_deref(),
            ),
            (
                Cow::Borrowed("@execution"),
                Value::from(target.map(|target| target.execution.to_vec())),
            ),
            nullable_text_binding("@marker_source", marker_source),
            nullable_text_binding(
                "@cloud_commands",
                cloud_commands
                    .map(|commands| serde_json::to_string(&commands).expect("only flags and tags"))
                    .as_deref(),
            ),
            text_binding("@checked_at", checked_at.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// The write that records the marker's `answer` for `provider` in `place`, keeping the rest of the
/// reading; the write is refused unless the place has a reading.
pub fn record_marker(
    provider: &ProviderId,
    place: Option<&Place>,
    answer: &MarkerAnswer,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UPDATE_MARKER_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider_name", provider.as_str()),
            (Cow::Borrowed("@place"), place_value(place)),
            text_binding("@marker_etag", answer.etag.as_str()),
            text_binding("@marker_build", answer.build.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Stores a settled outcome for later subscriptions or clears a replaced command’s outcome.
pub fn record_update(
    provider: &ProviderId,
    place: Option<&Place>,
    outcome: Option<&ProviderInstallUpdateProgress>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE provider_place_readings SET last_update_json=@outcome WHERE provider_name=@provider AND place=coalesce(@place,'')",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider", provider.as_str()),
            (Cow::Borrowed("@place"), place_value(place)),
            nullable_text_binding(
                "@outcome",
                outcome
                    .map(|outcome| serde_json::to_string(outcome).expect("the outcome serializes"))
                    .as_deref(),
            ),
        ]),
        expected_row_count: Some(1),
    }
}

/// Reads the last settled update in one place, or none until the first update ends there.
pub fn read_update(
    reader: &Connection,
    provider: &ProviderId,
    place: Option<&Place>,
) -> rusqlite::Result<Option<ProviderInstallUpdateProgress>> {
    reader.prepare_cached("SELECT last_update_json FROM provider_place_readings WHERE provider_name=?1 AND place=coalesce(?2,'') AND last_update_json IS NOT NULL")?
    .query_row(params![provider.as_str(),place_value(place)],|row|{
        let text:String=row.get(0)?;
        serde_json::from_str(&text).map_err(|error|conversion_failure(0, Type::Text,StoredJsonFault::from(error)))
    }).optional()
}

/// Compares release precedence, failing if either build cannot be compared as a semver version.
pub fn is_newer(
    current: &ProviderVersion,
    candidate: &ProviderVersion,
) -> Result<bool, semver::Error> {
    let current = semver::Version::parse(current.as_str())?;
    let candidate = semver::Version::parse(candidate.as_str())?;
    Ok(candidate.cmp_precedence(&current).is_gt())
}

/// The write that removes `provider`'s reading in `place`, a WSL distribution that is gone; a place
/// with no reading changes nothing.
pub fn forget_place(provider: &ProviderId, place: &Place) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(DELETE_PLACE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@provider_name", provider.as_str()),
            (Cow::Borrowed("@place"), place_value(Some(place))),
        ]),
        expected_row_count: None,
    }
}

/// Every place's reading of `provider`, in no set order: the caller orders the places. Fails when
/// the read fails or a stored value does not read as its type.
pub fn read_place_readings(
    connection: &Connection,
    provider: &ProviderId,
) -> rusqlite::Result<Vec<StoredPlaceReading>> {
    connection
        .prepare_cached(SELECT_READINGS_SQL)?
        .query_map([provider.as_str()], |row| reading_of_row(provider, row))?
        .collect()
}

/// `provider`'s reading in `place`, `None` when it has none. Fails as [`read_place_readings`] does.
pub fn read_place_reading(
    connection: &Connection,
    provider: &ProviderId,
    place: Option<&Place>,
) -> rusqlite::Result<Option<StoredPlaceReading>> {
    connection
        .prepare_cached(SELECT_READING_SQL)?
        .query_row(params![provider.as_str(), place_value(place)], |row| {
            reading_of_row(provider, row)
        })
        .optional()
}

/// Once a guest has a reading, the provider-wide report may belong to it. Check this
/// again at commit, since command checks run independently of capability refresh.
macro_rules! driver_reports_native {
    () => {
        "NOT EXISTS (SELECT 1 FROM provider_place_readings WHERE provider_name = @provider_name)"
    };
}
pub(crate) use driver_reports_native;

/// The native command's last check. Before any place has been checked, use the driver's
/// own report. Once a guest has a reading, the provider-wide report may belong to it.
pub fn read_native_installation(
    connection: &Connection,
    provider: &ProviderId,
) -> rusqlite::Result<Option<(ProviderInstallation, WireInstant)>> {
    if let Some(reading) = read_place_reading(connection, provider, None)? {
        return Ok(Some((reading.installation, reading.checked_at)));
    }
    connection
        .prepare_cached(concat!(
            "SELECT cli_version_raw, cli_version_semver, refreshed_at
               FROM driver_contract_meta
              WHERE provider_name = @provider_name AND ",
            driver_reports_native!(),
        ))?
        .query_row([provider.as_str()], |row| {
            Ok((
                ProviderInstallation::Installed {
                    can_update: false,
                    raw_version: optional_text_column(row, 0, ProviderVersion::new)?,
                    parsed_version: optional_text_column(row, 1, ProviderVersion::new)?,
                    latest_version: None,
                },
                text_column(row, 2, WireInstant::try_from)?,
            ))
        })
        .optional()
}

fn readings_schema_sql() -> String {
    let states = sql_list_of_every::<ProviderInstallationState>();
    let installed: &str = ProviderInstallationState::Installed.into();
    let raw_version_bound = printed_version_bound("raw_version");
    let parsed_version_bound = printed_version_bound("parsed_version");
    let latest_version_bound = printed_version_bound("latest_version");
    let marker_build_bound = printed_version_bound("marker_build");
    format!(
        "
-- ---------------------------------------------------------------------------
-- Provider place readings: one row per provider per place.
-- ---------------------------------------------------------------------------
-- The versions are provider-printed text, bounded as the wire bounds a printed version; the
-- marker's `ETag` is bounded as the marker check keeps it.
CREATE TABLE provider_place_readings (
  provider_name        TEXT NOT NULL,            -- the provider's open id
  -- The place as its wire JSON (`\"windows\"` or `{{\"distro\":…}}`); '' on a computer with one
  -- place, so the key never holds NULL.
  place                TEXT NOT NULL DEFAULT '',
  -- The tag of what the last check found.
  installation_state   TEXT NOT NULL CHECK(installation_state IN ({states})),
  -- The three versions, NULL unless installed.
  raw_version          TEXT CHECK(raw_version IS NULL OR ({raw_version_bound})),
  parsed_version       TEXT CHECK(parsed_version IS NULL OR ({parsed_version_bound})),
  latest_version       TEXT CHECK(latest_version IS NULL OR ({latest_version_bound})),
  -- Execution includes the script, interpreter and native vendor binary where present.
  can_update           INTEGER CHECK(can_update IN (0, 1)),
  command_path         TEXT,
  resolved_path        TEXT,
  execution            BLOB CHECK(length(execution) = 32),
  cloud_commands       TEXT CHECK(cloud_commands IS NULL OR
                             (execution IS NOT NULL AND json_valid(cloud_commands))),
  marker_source        TEXT,
  checked_at           TEXT NOT NULL,
  -- The latest-version marker's last `ETag` and the build it named, NULL until it answered once.
  marker_etag          TEXT CHECK(marker_etag IS NULL OR (length(marker_etag) > 0
                         AND length(marker_etag) <= {MARKER_ETAG_MAX_LEN}
                         AND instr(marker_etag, char(0)) = 0)),
  marker_build         TEXT CHECK(marker_build IS NULL OR ({marker_build_bound})),
  last_update_json     TEXT CHECK(last_update_json IS NULL OR (json_valid(last_update_json)
                         AND json_extract(last_update_json, '$.provider') IS provider_name
                         AND json_extract(last_update_json, '$.state') IN
                           ('updated', 'current', 'notUpdated', 'needsAdministrator'))),
  PRIMARY KEY (provider_name, place),
  CHECK (installation_state = '{installed}' OR raw_version IS NULL),
  CHECK (parsed_version IS NULL OR raw_version IS NOT NULL),
  CHECK (latest_version IS NULL OR parsed_version IS NOT NULL),
  CHECK ((resolved_path IS NULL) = (can_update IS NULL)),
  CHECK ((command_path IS NULL) = (resolved_path IS NULL)),
  CHECK ((installation_state = '{installed}') = (resolved_path IS NOT NULL)),
  CHECK ((resolved_path IS NULL) = (execution IS NULL)),
  CHECK ((marker_etag IS NULL) = (marker_build IS NULL))
) STRICT;
"
    )
}

// One row of `SELECT_READINGS_SQL`'s columns as the reading it stores.
fn reading_of_row(provider: &ProviderId, row: &Row<'_>) -> rusqlite::Result<StoredPlaceReading> {
    let installation = InstallationColumns {
        state: row.get(1)?,
        can_update: row.get(12)?,
        raw_version: row.get(2)?,
        parsed_version: row.get(3)?,
        latest_version: row.get(4)?,
    }
    .into_installation()
    .map_err(|error| conversion_failure(1, Type::Text, StoredJsonFault::from(error)))?;
    // An installed command always has its original path and the verified execution.
    let target = row
        .get::<_, Option<String>>(5)?
        .map(|resolved_path| -> rusqlite::Result<CommandTarget> {
            Ok(CommandTarget {
                command_path: PathBuf::from(row.get::<_, String>(10)?),
                resolved_path: PathBuf::from(resolved_path),
                execution: row.get(6)?,
            })
        })
        .transpose()?;
    let marker = row
        .get::<_, Option<String>>(8)?
        .map(|etag| -> rusqlite::Result<MarkerAnswer> {
            Ok(MarkerAnswer {
                etag: MarkerEtag::new(etag)
                    .map_err(|error| conversion_failure(8, Type::Text, error))?,
                build: text_column(row, 9, ProviderVersion::new)?,
            })
        })
        .transpose()?;
    Ok(StoredPlaceReading {
        provider: provider.clone(),
        place: place_column(row, 0)?,
        installation,
        target,
        checked_at: text_column(row, 7, WireInstant::try_from)?,
        marker_source: row.get(11)?,
        cloud_commands: optional_text_column(row, 13, |text| serde_json::from_str(&text))?,
        marker,
    })
}

fn conversion_failure(
    index: usize,
    column_type: Type,
    failure: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, column_type, Box::new(failure))
}

#[cfg(test)]
mod tests;
