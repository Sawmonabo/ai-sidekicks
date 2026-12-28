//! The store over `agent_definitions`: create, update, delete, orphan, reattach and list, each
//! write one write. The store mints every definition's id and writes the name's full-Unicode fold
//! beside it; its read of the name's holder only names a conflict ahead of the write, and the
//! unique index over the fold decides it.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, Row, named_params};
use sidekicks_contracts::agent::definition::refusal::AgentDefinitionUpdateRefusedReason;
use sidekicks_contracts::agent::definition::{AgentDefinitionId, ProviderLoadErrors, ToolName};
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{UuidText, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_safe_int_column, optional_text_column, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use sidekicks_workspace::project::records::session_project_sql;

use crate::definition::file::AgentFileRecord;
use crate::definition::record::RecordTable;
use crate::definition::registry::recovery::{Approval, Receipt};
use crate::definition::registry::source::Edit;
use crate::errors::AgentDefinitionRefusal;
use sidekicks_ipc::registry::HandlerError;
use tokio_util::sync::CancellationToken;

/// The statements the store's reads prepare on a read connection: one definition, three lists
/// and the holder of a name.
pub const AGENT_DEFINITION_STORE_STATEMENT_CAPACITY: usize = 5;

// The saved agents' rows are the records attached to a provider's agent file.
const AGENT_DEFINITION_RECORDS: RecordTable = RecordTable {
    table: "agent_definitions",
};

const ORIGIN_OURS: &str = "ours";
const ORIGIN_PLUGIN: &str = "plugin";
const SCOPE_GLOBAL: &str = "global";
const SCOPE_PROJECT: &str = "project";

const DEFINITION_COLUMNS: &str = "id, name, description, icon, accent_hue, origin, plugin_name,
    scope_ref, source_path, orphaned, hooks, memory_scope, bindings, turn_cap, instructions, goal,
    tool_allowlist, created_at, updated_at, load_errors, distro, source_revision, native_options";

// During an uncertain publication or deletion keep the last complete record and
// reserve its name, but do not hand its configuration to a new run or export.
const SETTLED: &str = "(orphaned = 1 OR NOT EXISTS (
    SELECT 1 FROM library_writes AS intent
    WHERE intent.kind = 'definition' AND intent.committed = 0
      AND intent.place IS agent_definitions.distro
      AND json_extract(intent.operation, '$.path') = agent_definitions.source_path
))";

const INSERT_DEFINITION_SQL: &str = "INSERT INTO agent_definitions (
    id, name, name_folded, description, icon, accent_hue, origin, plugin_name, scope, scope_ref,
    source_path, hooks, memory_scope, bindings, turn_cap, instructions, goal, tool_allowlist,
    created_at, updated_at, load_errors, distro, source_revision, native_options
  ) VALUES (
    @id, @name, @name_folded, @description, @icon, @accent_hue, @origin, @plugin_name, @scope,
    @scope_ref, @source_path, @hooks, @memory_scope, @bindings, @turn_cap, @instructions, @goal,
    @tool_allowlist, @created_at, @created_at, @load_errors, @distro, @source_revision, @native_options
  )";

// The origin, scope and file stay: a rename or an edit never moves a definition to another place.
const UPDATE_DEFINITION_SQL: &str = "UPDATE agent_definitions SET
    name = @name, name_folded = @name_folded, description = @description, icon = @icon,
    accent_hue = @accent_hue, hooks = @hooks, memory_scope = @memory_scope, bindings = @bindings,
    turn_cap = @turn_cap, instructions = @instructions, goal = @goal,
    tool_allowlist = @tool_allowlist, updated_at = @updated_at, load_errors = @load_errors,
    orphaned = @orphaned, source_revision = @source_revision, native_options = @native_options
  WHERE id = @id";

// Matches only the row still at the file the delete read, so a row moved since keeps its file.
const DELETE_DEFINITION_SQL: &str =
    "DELETE FROM agent_definitions WHERE id = @id AND source_path = @source_path";

const NAME_HOLDER_SQL: &str = "SELECT id FROM agent_definitions
  WHERE orphaned = 0 AND load_errors = '[]' AND origin = @origin AND plugin_name = @plugin_name
    AND scope = @scope AND scope_ref = @scope_ref AND distro IS @distro
    AND name_folded = @name_folded AND id <> @except_id
  LIMIT 1";

// No definition holds the empty id, so a create's name check excludes none.
const NO_DEFINITION_EXCLUDED: &str = "";

/// Where a definition's file lives: ours, a provider's own, or a plugin's, which is read-only.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum DefinitionOrigin {
    /// This product's own agent file.
    Ours,
    /// The provider's own agent file.
    Provider(ProviderId),
    /// A plugin's agent file, under the installing plugin's name.
    Plugin(NonEmptyText),
}

impl DefinitionOrigin {
    /// Only a provider's own files and installed plugins inherit its native defaults.
    pub(super) fn native_to(&self, provider: &ProviderId) -> bool {
        match self {
            Self::Provider(origin) => origin == provider,
            Self::Plugin(_) => true,
            Self::Ours => false,
        }
    }
}

/// Where a definition sits: its origin, and the project it belongs to, `None` for every project.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct DefinitionPlace {
    /// The origin.
    pub(in crate::definition) origin: DefinitionOrigin,
    /// The distribution holding this file, absent for a native file.
    pub(in crate::definition) distribution: Option<WslPlace>,
    /// The project, `None` at global scope.
    pub(in crate::definition) project_id: Option<ProjectId>,
}

impl DefinitionPlace {
    /// A global definition authored here is shared across host and distribution sessions.
    pub(super) fn shared(&self) -> bool {
        self.project_id.is_none() && matches!(self.origin, DefinitionOrigin::Ours)
    }
}

/// One stored definition.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::definition) struct StoredDefinition {
    /// The id the store minted, kept across every rename.
    pub(in crate::definition) definition_id: AgentDefinitionId,
    /// Where it sits.
    pub(in crate::definition) place: DefinitionPlace,
    /// Its file, or on an orphaned row the last path the file was known at.
    pub(in crate::definition) source_path: PathBuf,
    /// Evidence of the original file, including keys the provider parser ignores.
    pub(in crate::definition) source_revision: Option<String>,
    /// Whether its file went outside the app and the row is neither reattached nor discarded.
    pub(in crate::definition) is_orphaned: bool,
    /// A failed parse keeps the last readable values for repair.
    pub(in crate::definition) load_errors: ProviderLoadErrors,
    /// What it sets.
    pub(in crate::definition) fields: AgentFileRecord,
    /// When it was created.
    pub(in crate::definition) created_at: WireInstant,
    /// When it last changed.
    pub(in crate::definition) updated_at: WireInstant,
}

impl StoredDefinition {
    /// A provider-specific load error leaves other bindings available. A failed source read
    /// or a duplicate label leaves only repair data, even for a newly registered provider.
    pub(super) fn load_failed_on(&self, provider: &ProviderId) -> bool {
        self.load_errors
            .as_slice()
            .iter()
            .any(|error| error.source_unavailable.is_some() || error.provider == *provider)
    }
}

/// Why a definition's read or write failed; a refused or failed write kept nothing.
#[derive(Debug, thiserror::Error)]
pub(in crate::definition) enum AgentDefinitionStoreError {
    #[error("The operation was canceled.")]
    Canceled,
    /// The definition is not on this machine, or its name is held in its place.
    #[error(transparent)]
    Refused(#[from] AgentDefinitionRefusal),
    /// The writer did not keep the write.
    #[error("the saved agents' write was not kept")]
    Write(#[from] WriteError),
    /// SQLite refused a read, or a stored value did not read as its type; the registry is
    /// unreadable.
    #[error("a read of the saved agents failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed or a connection did not open; the registry is unreadable.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A JSON column's value could not be written.
    #[error("a saved agent's value could not be put in its column")]
    Json(#[from] serde_json::Error),
    /// The definition's own file could not be deleted; its record stands.
    #[error("deleting the agent file {} failed", path.display())]
    DeleteFile {
        /// The file.
        path: PathBuf,
        /// The file system's failure.
        #[source]
        failure: io::Error,
    },
}

/// The first effect is either publication on disk or admission to the database.
/// After publication, always commit the record and journal together, even on cancellation.
pub(super) enum Commit<'a> {
    Published(WriteStatement),
    Pending(&'a CancellationToken),
}

impl Commit<'_> {
    fn batch(
        self,
        mut changes: Vec<WriteStatement>,
    ) -> Result<Vec<WriteStatement>, AgentDefinitionStoreError> {
        match self {
            Self::Published(disposition) => changes.push(disposition),
            Self::Pending(stop) if stop.is_cancelled() => {
                return Err(AgentDefinitionStoreError::Canceled);
            }
            Self::Pending(_) => {}
        }
        Ok(changes)
    }
}

/// Creates, updates, deletes and lists saved agent definitions, reading through the daemon's read
/// pool and writing through its writer.
pub(in crate::definition) struct AgentDefinitionStore {
    pub(super) pool: Arc<DatabaseReadPool>,
    pub(super) writer: Arc<DatabaseWriter>,
}

impl AgentDefinitionStore {
    /// The store reading through `pool`, which prepares
    /// [`AGENT_DEFINITION_STORE_STATEMENT_CAPACITY`] statements, and writing through `writer`.
    pub(in crate::definition) fn new(
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
    ) -> Self {
        Self { pool, writer }
    }

    /// Stores a new definition at `place` whose file is `source_path`, under a freshly minted id.
    /// Fails with [`AgentDefinitionRefusal::NameConflict`] when another definition in that place
    /// holds the name by case fold, writing nothing.
    pub(in crate::definition) async fn create(
        &self,
        place: DefinitionPlace,
        source_path: &Path,
        source_revision: Option<String>,
        fields: AgentFileRecord,
        commit: Commit<'_>,
    ) -> Result<StoredDefinition, AgentDefinitionStoreError> {
        let name_folded = fold_name(fields.name.as_str());
        self.refuse_held_name(&place, &fields.name, &name_folded, None)
            .await?;
        let (stored, insert) = Self::insert(place, source_path, source_revision, fields, &[])?;
        if let Err(error) = self.writer.write(commit.batch(vec![insert])?).await {
            return Err(self
                .refusal_for_write(
                    error,
                    &stored.place,
                    &stored.fields.name,
                    &name_folded,
                    None,
                )
                .await);
        }
        Ok(stored)
    }

    /// Builds the same insert for a whole import or a set of changed files.
    pub(super) fn insert(
        place: DefinitionPlace,
        source_path: &Path,
        source_revision: Option<String>,
        fields: AgentFileRecord,
        load_errors: &[sidekicks_contracts::agent::definition::ProviderLoadError],
    ) -> Result<(StoredDefinition, WriteStatement), AgentDefinitionStoreError> {
        let name_folded = fold_name(fields.name.as_str());
        let definition_id =
            AgentDefinitionId::try_from(mint_uuid_v7()).expect("a minted UUID is a definition id");
        let created_at = WireInstant::now();
        let place_columns = PlaceColumns::of(&place);
        let mut bindings = field_bindings(&fields, &name_folded)?;
        bindings.extend([
            text_binding("@id", definition_id.text().as_str()),
            text_binding("@origin", &place_columns.origin),
            text_binding("@plugin_name", &place_columns.plugin_name),
            text_binding("@scope", place_columns.scope),
            nullable_text_binding("@distro", place_columns.distro.as_deref()),
            text_binding("@scope_ref", &place_columns.scope_ref),
            text_binding("@source_path", &source_path.to_string_lossy()),
            nullable_text_binding("@source_revision", source_revision.as_deref()),
            text_binding("@created_at", created_at.as_str()),
            text_binding("@load_errors", &serde_json::to_string(load_errors)?),
        ]);
        let insert = WriteStatement {
            sql: Cow::Borrowed(INSERT_DEFINITION_SQL),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: None,
        };
        Ok((
            StoredDefinition {
                definition_id,
                load_errors: ProviderLoadErrors::new(load_errors.to_vec())
                    .expect("one failure per provider"),
                place,
                source_path: source_path.to_path_buf(),
                source_revision,
                is_orphaned: false,
                fields,
                created_at: created_at.clone(),
                updated_at: created_at,
            },
            insert,
        ))
    }

    /// Replaces what `stored` sets, keeping its id, place and file; a rename rewrites the
    /// fold. Fails with [`AgentDefinitionRefusal::NotFound`] for a definition not on this machine
    /// and with [`AgentDefinitionRefusal::NameConflict`] for a name another definition in its
    /// place holds, writing nothing.
    pub(in crate::definition) async fn update(
        &self,
        stored: StoredDefinition,
        fields: AgentFileRecord,
        commit: Commit<'_>,
    ) -> Result<StoredDefinition, AgentDefinitionStoreError> {
        let definition_id = stored.definition_id;
        let name_folded = fold_name(fields.name.as_str());
        self.refuse_held_name(
            &stored.place,
            &fields.name,
            &name_folded,
            Some(definition_id),
        )
        .await?;
        let (updated_at, update) = Self::revision(
            &stored,
            &fields,
            stored.load_errors.as_slice(),
            stored.is_orphaned,
            stored.source_revision.as_deref(),
        )?;
        if let Err(error) = self.writer.write(commit.batch(vec![update])?).await {
            if error.refused_statement_index().is_some() {
                return Err(AgentDefinitionRefusal::NotFound { definition_id }.into());
            }
            return Err(self
                .refusal_for_write(
                    error,
                    &stored.place,
                    &fields.name,
                    &name_folded,
                    Some(definition_id),
                )
                .await);
        }
        Ok(StoredDefinition {
            fields,
            updated_at,
            ..stored
        })
    }

    /// Prepares a revision for one edit or a whole file-watch batch.
    pub(super) fn revision(
        stored: &StoredDefinition,
        fields: &AgentFileRecord,
        load_errors: &[sidekicks_contracts::agent::definition::ProviderLoadError],
        orphaned: bool,
        source_revision: Option<&str>,
    ) -> Result<(WireInstant, WriteStatement), AgentDefinitionStoreError> {
        let definition_id = stored.definition_id;
        let name_folded = fold_name(fields.name.as_str());
        // Two consecutive writes in one millisecond must invalidate a delete confirmation.
        let next = stored
            .updated_at
            .timestamp()
            .and_then(|last| last.checked_add(SignedDuration::from_millis(1)).ok())
            .ok_or(AgentDefinitionRefusal::Unreadable)?;
        let updated_at = WireInstant::from_timestamp(Timestamp::now().max(next))
            .ok_or(AgentDefinitionRefusal::Unreadable)?;
        let mut bindings = field_bindings(fields, &name_folded)?;
        bindings.extend([
            text_binding("@id", definition_id.text().as_str()),
            text_binding("@updated_at", updated_at.as_str()),
            nullable_text_binding("@source_revision", source_revision),
            text_binding("@load_errors", &serde_json::to_string(load_errors)?),
            (
                Cow::Borrowed("@orphaned"),
                Value::Integer(i64::from(orphaned)),
            ),
        ]);
        let update = WriteStatement {
            sql: Cow::Borrowed(UPDATE_DEFINITION_SQL),
            bindings: StatementBindings::Named(bindings),
            expected_row_count: Some(1),
        };
        Ok((updated_at, update))
    }

    /// Delete the selected editable row after removing its verified file. A file failure
    /// leaves the row in place, and a failed database write leaves it for the next scan.
    pub(in crate::definition) async fn delete(
        &self,
        spawner: &sidekicks_platforms::Spawner,
        stored: &StoredDefinition,
        base: &Path,
        approval: Approval,
    ) -> Result<(), AgentDefinitionStoreError> {
        if approval.canceled() {
            return Err(AgentDefinitionStoreError::Canceled);
        }
        let definition_id = stored.definition_id;
        let mut changes = vec![Self::remove(stored)];
        if !stored.is_orphaned {
            let stale = || AgentDefinitionRefusal::UpdateRefused {
                definition_id,
                reason: AgentDefinitionUpdateRefusedReason::SourceChanged,
            };
            let edit = Edit::Remove(
                base.to_owned(),
                stored.source_path.clone(),
                stored.source_revision.clone().ok_or_else(stale)?,
                definition_id,
            );
            changes.push(approval.commit(false));
            let removed =
                crate::wsl::edit(spawner, stored.place.distribution.as_ref(), edit, approval)
                    .await
                    .map_err(|error| match error {
                        HandlerError::Canceled => AgentDefinitionStoreError::Canceled,
                        error @ (HandlerError::Refused(_) | HandlerError::Internal(_)) => {
                            AgentDefinitionStoreError::DeleteFile {
                                path: stored.source_path.clone(),
                                failure: io::Error::other(error),
                            }
                        }
                    })?;
            if !matches!(removed, Some(Receipt::Removed)) {
                return Err(stale().into());
            }
        }
        match self.writer.write(changes).await {
            Ok(_) => Ok(()),
            Err(error) if error.refused_statement_index().is_some() => {
                Err(AgentDefinitionRefusal::NotFound { definition_id }.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Removes the record at its last path. Does not touch the file.
    pub(super) fn remove(stored: &StoredDefinition) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(DELETE_DEFINITION_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", stored.definition_id.text().as_str()),
                text_binding("@source_path", &stored.source_path.to_string_lossy()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// Leaves `definition_id` orphaned at `last_path`, the path its provider file was last known
    /// at, keeping every field the record holds; a record moved or orphaned since is left as it is.
    pub(super) fn orphan(definition_id: AgentDefinitionId, last_path: &Path) -> WriteStatement {
        AGENT_DEFINITION_RECORDS.orphan(definition_id.text().as_str(), last_path)
    }

    /// Reattaches orphaned `definition_id` to the picked file at `path` with its verified
    /// fields and the original record's metadata. Fails with
    /// [`AgentDefinitionRefusal::NotFound`] for a definition not on this machine and with
    /// [`AgentDefinitionRefusal::UpdateRefused`] (`notOrphaned`) for one that is not orphaned,
    /// writing nothing.
    pub(in crate::definition) async fn reattach(
        &self,
        definition_id: AgentDefinitionId,
        path: &Path,
        source_revision: String,
        fields: AgentFileRecord,
        discovered: Option<&StoredDefinition>,
        commit: Commit<'_>,
    ) -> Result<StoredDefinition, AgentDefinitionStoreError> {
        let stored = Self::read_existing(&self.pool, definition_id).await?;
        let not_orphaned = AgentDefinitionRefusal::UpdateRefused {
            definition_id,
            reason: AgentDefinitionUpdateRefusedReason::NotOrphaned,
        };
        if !stored.is_orphaned {
            return Err(not_orphaned.into());
        }
        let reattach = AGENT_DEFINITION_RECORDS.reattach(definition_id.text().as_str(), path);
        let (updated_at, revision) =
            Self::revision(&stored, &fields, &[], true, Some(&source_revision))?;
        let mut changes: Vec<_> = discovered.into_iter().map(Self::remove).collect();
        changes.extend([revision, reattach]);
        match self.writer.write(commit.batch(changes)?).await {
            Ok(_) => Ok(StoredDefinition {
                updated_at,
                fields,
                load_errors: ProviderLoadErrors::new(Vec::new()).expect("no errors"),
                source_path: path.to_path_buf(),
                source_revision: Some(source_revision),
                is_orphaned: false,
                ..stored
            }),
            // Reattached, discarded or deleted since the read: no longer an orphaned record.
            Err(error) if error.refused_statement_index().is_some() => Err(not_orphaned.into()),
            Err(error) => Err(error.into()),
        }
    }

    /// Lists definitions by folded name, optionally scoped to the session's project and global
    /// definitions. A failed read leaves the caller without a pack.
    pub(in crate::definition) async fn list(
        pool: &DatabaseReadPool,
        session_id: Option<SessionId>,
    ) -> Result<Vec<StoredDefinition>, AgentDefinitionStoreError> {
        Self::read_list(pool, session_id, SETTLED).await
    }

    /// Include quarantined records so a scan keeps their names reserved.
    pub(super) async fn for_scan(
        pool: &DatabaseReadPool,
    ) -> Result<Vec<StoredDefinition>, AgentDefinitionStoreError> {
        Self::read_list(pool, None, "1").await
    }

    async fn read_list(
        pool: &DatabaseReadPool,
        session_id: Option<SessionId>,
        selection: &'static str,
    ) -> Result<Vec<StoredDefinition>, AgentDefinitionStoreError> {
        pool.read(ReadLength::Long, move |connection| {
            let scope = session_id.map_or_default(|_| {
                format!(
                    "AND orphaned = 0
                 AND (scope = '{SCOPE_GLOBAL}' OR scope_ref = {})
                 AND ((scope = '{SCOPE_GLOBAL}' AND origin = '{ORIGIN_OURS}')
                   OR distro IS (SELECT json_extract(place, '$.distro')
                                 FROM sessions WHERE id = ?1))",
                    session_project_sql("?1"),
                )
            });
            let mut statement = connection.prepare_cached(&format!(
                "SELECT {DEFINITION_COLUMNS} FROM agent_definitions WHERE {selection} {scope}
                 ORDER BY name_folded, id"
            ))?;
            let rows = if let Some(id) = session_id {
                statement.query_map([id.text().as_str()], read_definition_row)?
            } else {
                statement.query_map([], read_definition_row)?
            };
            let definitions = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(definitions)
        })
        .await
    }

    /// Reads a single portable record at a time so an export never holds the whole library.
    pub(super) async fn next_for_export(
        pool: &DatabaseReadPool,
        after: Option<AgentDefinitionId>,
    ) -> Result<Option<StoredDefinition>, AgentDefinitionStoreError> {
        pool.read(ReadLength::Short, move |connection| {
            let mut statement = connection.prepare(&format!(
                "SELECT {DEFINITION_COLUMNS} FROM agent_definitions
                 WHERE id > ?1 AND {SETTLED} ORDER BY id LIMIT 1"
            ))?;
            let after = after.map(|id| id.text());
            let cursor = after.as_ref().map_or("", UuidText::as_str);
            Ok(statement
                .query_row([cursor], read_definition_row)
                .optional()?)
        })
        .await
    }

    /// Reads one definition by id. Refuses a missing id and propagates database failures.
    pub(in crate::definition) async fn read_existing(
        pool: &DatabaseReadPool,
        definition_id: AgentDefinitionId,
    ) -> Result<StoredDefinition, AgentDefinitionStoreError> {
        let stored = pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&format!(
                    "SELECT {DEFINITION_COLUMNS} FROM agent_definitions WHERE id = @id AND {SETTLED}"
                ))?;
                let stored = statement
                    .query_row(
                        named_params! { "@id": definition_id.text().as_str() },
                        read_definition_row,
                    )
                    .optional()?;
                Ok::<_, AgentDefinitionStoreError>(stored)
            })
            .await?;
        stored.ok_or_else(|| AgentDefinitionRefusal::NotFound { definition_id }.into())
    }

    // Names a conflict before the write; the unique index still decides one this read misses.
    pub(super) async fn refuse_held_name(
        &self,
        place: &DefinitionPlace,
        name: &ToolName,
        name_folded: &str,
        except: Option<AgentDefinitionId>,
    ) -> Result<(), AgentDefinitionStoreError> {
        match self.read_name_holder(place, name_folded, except).await? {
            None => Ok(()),
            Some(holder) => Err(AgentDefinitionRefusal::NameConflict {
                name: name.clone(),
                existing_definition_id: Some(holder),
            }
            .into()),
        }
    }

    async fn read_name_holder(
        &self,
        place: &DefinitionPlace,
        name_folded: &str,
        except: Option<AgentDefinitionId>,
    ) -> Result<Option<AgentDefinitionId>, AgentDefinitionStoreError> {
        let place_columns = PlaceColumns::of(place);
        let name_folded = name_folded.to_owned();
        self.pool
            .read(ReadLength::Short, move |connection| {
                Ok(read_name_holder(
                    connection,
                    &place_columns,
                    &name_folded,
                    except,
                )?)
            })
            .await
    }

    // The refusal for a write SQLite failed: the name index's refusal is the name conflict,
    // naming the holder it can still read; any other failure stands as it came.
    async fn refusal_for_write(
        &self,
        error: WriteError,
        place: &DefinitionPlace,
        name: &ToolName,
        name_folded: &str,
        except: Option<AgentDefinitionId>,
    ) -> AgentDefinitionStoreError {
        if !is_name_index_refusal(&error) {
            return error.into();
        }
        match self.read_name_holder(place, name_folded, except).await {
            Ok(existing_definition_id) => AgentDefinitionRefusal::NameConflict {
                name: name.clone(),
                existing_definition_id,
            }
            .into(),
            Err(read_failure) => read_failure,
        }
    }
}

/// A place as the table's columns spell it.
struct PlaceColumns {
    origin: String,
    plugin_name: String,
    scope: &'static str,
    scope_ref: String,
    distro: Option<String>,
}

impl PlaceColumns {
    fn of(place: &DefinitionPlace) -> Self {
        let (origin, plugin_name) = match &place.origin {
            DefinitionOrigin::Ours => (ORIGIN_OURS.to_owned(), String::new()),
            DefinitionOrigin::Provider(provider) => (provider.as_str().to_owned(), String::new()),
            DefinitionOrigin::Plugin(plugin) => {
                (ORIGIN_PLUGIN.to_owned(), plugin.as_str().to_owned())
            }
        };
        let (scope, scope_ref) = match &place.project_id {
            None => (SCOPE_GLOBAL, String::new()),
            Some(project_id) => (SCOPE_PROJECT, project_id.text().as_str().to_owned()),
        };
        Self {
            origin,
            plugin_name,
            scope,
            scope_ref,
            distro: place
                .distribution
                .as_ref()
                .map(|place| place.distro.as_str().to_owned()),
        }
    }
}

fn read_name_holder(
    connection: &Connection,
    place: &PlaceColumns,
    name_folded: &str,
    except: Option<AgentDefinitionId>,
) -> rusqlite::Result<Option<AgentDefinitionId>> {
    let except_text = except.map(|id| id.text());
    let mut statement = connection.prepare_cached(NAME_HOLDER_SQL)?;
    statement
        .query_row(
            named_params! {
                "@origin": place.origin,
                "@plugin_name": place.plugin_name,
                "@scope": place.scope,
                "@distro": place.distro,
                "@scope_ref": place.scope_ref,
                "@name_folded": name_folded,
                "@except_id": except_text.as_ref().map_or(NO_DEFINITION_EXCLUDED, |id| id.as_str()),
            },
            |row| text_column(row, 0, closed_word::<AgentDefinitionId>),
        )
        .optional()
}

// Whether SQLite failed the write because the name index refused the folded name; the primary
// key is its own constraint code, so only the name index answers this one.
fn is_name_index_refusal(error: &WriteError) -> bool {
    error.failed_statement().is_some_and(|(_index, failure)| {
        failure.sqlite_extended_error_code() == Some(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
    })
}

// The bindings of what `fields` sets, shared by the insert and the update.
fn field_bindings(
    fields: &AgentFileRecord,
    name_folded: &str,
) -> Result<Vec<(Cow<'static, str>, Value)>, serde_json::Error> {
    let native_options = fields
        .native
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let tool_allowlist = fields
        .tool_allowlist
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let hooks = fields
        .hooks
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let accent_hue = fields.accent_hue.map(word_text).transpose()?;
    let memory_scope = fields.memory_scope.map(word_text).transpose()?;
    let turn_cap = fields.turn_cap.map_or(Value::Null, |cap| {
        Value::Integer(i64::try_from(cap.get()).expect("a safe integer fits SQLite's integer"))
    });
    Ok(vec![
        text_binding("@name", fields.name.as_str()),
        text_binding("@name_folded", name_folded),
        text_binding("@description", &fields.description),
        nullable_text_binding("@icon", fields.icon.as_ref().map(NonEmptyText::as_str)),
        nullable_text_binding("@accent_hue", accent_hue.as_deref()),
        nullable_text_binding("@native_options", native_options.as_deref()),
        nullable_text_binding("@hooks", hooks.as_deref()),
        nullable_text_binding("@memory_scope", memory_scope.as_deref()),
        text_binding("@bindings", &serde_json::to_string(&fields.bindings)?),
        (Cow::Borrowed("@turn_cap"), turn_cap),
        text_binding("@instructions", &fields.instructions),
        nullable_text_binding("@goal", fields.goal.as_deref()),
        nullable_text_binding("@tool_allowlist", tool_allowlist.as_deref()),
    ])
}

// A closed set's member as its serde spelling, which the column's CHECK lists.
fn word_text(word: impl serde::Serialize) -> Result<String, serde_json::Error> {
    Ok(serde_json::to_value(word)?
        .as_str()
        .expect("a closed set's member serializes as a string")
        .to_owned())
}

// One row of `DEFINITION_COLUMNS`.
fn read_definition_row(row: &Row<'_>) -> rusqlite::Result<StoredDefinition> {
    let origin: String = row.get(5)?;
    let origin = match origin.as_str() {
        ORIGIN_OURS => DefinitionOrigin::Ours,
        ORIGIN_PLUGIN => DefinitionOrigin::Plugin(text_column(row, 6, closed_word)?),
        _ => DefinitionOrigin::Provider(text_column(row, 5, closed_word)?),
    };
    let scope_ref: String = row.get(7)?;
    let project_id = if scope_ref.is_empty() {
        None
    } else {
        Some(text_column(row, 7, closed_word)?)
    };
    let source_path: String = row.get(8)?;
    let orphaned: i64 = row.get(9)?;
    Ok(StoredDefinition {
        definition_id: text_column(row, 0, closed_word)?,
        place: DefinitionPlace {
            origin,
            project_id,
            distribution: optional_text_column(row, 20, closed_word)?
                .map(|distro| WslPlace { distro }),
        },
        source_path: PathBuf::from(source_path),
        source_revision: row.get(21)?,
        is_orphaned: orphaned == 1,
        fields: AgentFileRecord {
            native: optional_text_column(row, 22, |text| serde_json::from_str(&text))?,
            name: text_column(row, 1, closed_word)?,
            description: row.get(2)?,
            icon: optional_text_column(row, 3, closed_word)?,
            accent_hue: optional_text_column(row, 4, closed_word)?,
            bindings: text_column(row, 12, |text| serde_json::from_str(&text))?,
            instructions: row.get(14)?,
            goal: row.get(15)?,
            tool_allowlist: optional_text_column(row, 16, |text| serde_json::from_str(&text))?,
            turn_cap: optional_safe_int_column(row, 13)?,
            hooks: optional_text_column(row, 10, |text| serde_json::from_str(&text))?,
            memory_scope: optional_text_column(row, 11, closed_word)?,
        },
        load_errors: text_column(row, 19, |text| serde_json::from_str(&text))?,
        created_at: text_column(row, 17, closed_word)?,
        updated_at: text_column(row, 18, closed_word)?,
    })
}

#[cfg(test)]
mod tests;
