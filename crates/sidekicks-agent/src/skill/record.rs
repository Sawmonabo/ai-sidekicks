//! The stable id attached to a folder and the choices that never enter a provider's own files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;
use rusqlite::types::Value;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::skill::{SkillAvailability, SkillId, SkillProviderAvailability};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};

use super::refusal::internal;
use crate::definition::record::RecordTable;

/// The same rules apply to a missing skill folder and a missing agent file.
pub(super) const RECORDS: RecordTable = RecordTable {
    table: "skill_records",
};

/// The choices kept with one folder through a rename or reattachment.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Record {
    /// Distribution owning the folder. Native folders have no distribution.
    pub(super) place: Option<WslPlace>,
    /// Stable id, also used for temporary writes.
    pub(super) id: SkillId,
    /// The provider whose root contains the folder, absent on our own skills.
    pub(super) provider: Option<ProviderId>,
    /// The attached project, absent on personal skills.
    pub(super) project: Option<ProjectId>,
    /// The last confirmed path.
    pub(super) folder: PathBuf,
    /// Whether the last scan found the folder gone.
    pub(super) orphaned: bool,
    /// Only the switches a person set.
    pub(super) switches: HashMap<ProviderId, bool>,
    /// The chosen icon.
    pub(super) icon: Option<NonEmptyText>,
    /// The creation request's id, absent for a folder made outside.
    pub(super) key: Option<String>,
    /// The hash of that request.
    pub(super) hash: Option<String>,
    /// A retry matches only the last edit and the exact bytes it left in place.
    pub(super) last_update: Option<String>,
}

impl Record {
    /// A newly discovered folder or one being created.
    pub(super) fn new(
        folder: PathBuf,
        place: Option<WslPlace>,
        provider: Option<ProviderId>,
        project: Option<ProjectId>,
    ) -> Self {
        Self {
            place,
            id: SkillId::try_from(mint_uuid_v7()).expect("a minted id is a UUID"),
            provider,
            project,
            folder,
            orphaned: false,
            switches: HashMap::new(),
            icon: None,
            key: None,
            hash: None,
            last_update: None,
        }
    }

    /// A new provider gets the origin default until someone sets its switch.
    pub(super) fn availability(&self, providers: &[&ProviderDescriptor]) -> SkillAvailability {
        SkillAvailability::new(
            providers
                .iter()
                .map(|descriptor| descriptor.provider_id())
                .map(|provider| SkillProviderAvailability {
                    provider: provider.clone(),
                    available: self.switches.get(&provider).copied().unwrap_or_else(|| {
                        self.provider.as_ref().is_none_or(|home| home == &provider)
                    }),
                })
                .collect(),
        )
        .expect("one switch per registered provider")
    }

    /// Adds or updates the record without transferring its key to any other id.
    pub(super) fn save(&self) -> WriteStatement {
        let nullable =
            |value: Option<&str>| value.map_or(Value::Null, |value| Value::Text(value.to_owned()));
        statement(
            "INSERT INTO skill_records
             (id, origin_provider, project_id, source_path, orphaned, availability, icon, create_key, create_request_hash, last_update, place)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET origin_provider = excluded.origin_provider,
             project_id = excluded.project_id, source_path = excluded.source_path,
             orphaned = excluded.orphaned, availability = excluded.availability, icon = excluded.icon,
             last_update = excluded.last_update",
            vec![
                self.id.text().as_str().to_owned().into(),
                nullable(self.provider.as_ref().map(ProviderId::as_str)),
                self.project.as_ref().map_or(Value::Null, |id| id.text().as_str().to_owned().into()),
                self.folder.to_string_lossy().into_owned().into(), i64::from(self.orphaned).into(),
                serde_json::to_string(&self.switches).expect("provider switches are JSON").into(),
                nullable(self.icon.as_ref().map(NonEmptyText::as_str)),
                nullable(self.key.as_deref()), nullable(self.hash.as_deref()), nullable(self.last_update.as_deref()),
                nullable(self.place.as_ref().map(|place| place.distro.as_str())),
            ],
        )
    }

    /// Removes only this record, leaving its files alone.
    pub(super) fn discard(&self) -> WriteStatement {
        statement(
            "DELETE FROM skill_records WHERE id = ?",
            vec![self.id.text().as_str().to_owned().into()],
        )
    }
}

/// A single-row statement that cannot silently miss its record.
pub(super) fn statement(sql: &'static str, values: Vec<Value>) -> WriteStatement {
    WriteStatement {
        sql: sql.into(),
        bindings: StatementBindings::Positional(values),
        expected_row_count: Some(1),
    }
}

/// Creation keys identify requests across all distributions.
pub(super) async fn read_creation(
    pool: &DatabaseReadPool,
    key: String,
) -> Result<Option<(SkillId, String)>, HandlerError> {
    pool.read(ReadLength::Short, move |connection| {
        let prior = connection
            .query_row(
                "SELECT id, create_request_hash FROM skill_records WHERE create_key = ?1",
                [key],
                |row| Ok((text_column(row, 0, closed_word)?, row.get(1)?)),
            )
            .optional()?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(prior)
    })
    .await
    .map_err(internal)
}

/// Restores records before a discovery pass decides which folders have returned.
pub(super) async fn read_records(
    pool: &DatabaseReadPool,
    place: Option<&WslPlace>,
) -> Result<HashMap<PathBuf, Record>, HandlerError> {
    let place = place.cloned();
    pool.read(ReadLength::Long, move |connection| {
        let mut statement = connection.prepare_cached(
            "SELECT id, origin_provider, project_id, source_path, orphaned, availability, icon,
                    create_key, create_request_hash, last_update FROM skill_records WHERE place IS ?1",
        )?;
        let records = statement
            .query_map([place.as_ref().map(|place| place.distro.as_str())], |row| {
                let folder = Path::new(&row.get::<_, String>(3)?).to_owned();
                Ok((
                    folder.clone(),
                    Record {
                        place: place.clone(),
                        id: text_column(row, 0, closed_word)?,
                        provider: optional_text_column(row, 1, closed_word)?,
                        project: optional_text_column(row, 2, closed_word)?,
                        folder,
                        orphaned: row.get(4)?,
                        switches: text_column(row, 5, |text| serde_json::from_str(&text))?,
                        icon: optional_text_column(row, 6, closed_word)?,
                        key: row.get(7)?,
                        hash: row.get(8)?,
                        last_update: row.get(9)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(records)
    })
    .await
    .map_err(internal)
}
