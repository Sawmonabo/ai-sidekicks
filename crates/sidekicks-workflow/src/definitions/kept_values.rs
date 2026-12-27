//! The values a `Keep for later runs` step keeps for its workflow, one per name, which later runs
//! read as `$vars`. They belong to the workflow, not to a version, and sit in `workflow_node_state`
//! under the empty node id. A value above the inline cap is kept as the reference to a one-item
//! payload artifact, whose id its row's `artifact_id` names and which the read resolves back to
//! the value.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, named_params};
use serde_json::Value;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kept_values::{
    WorkflowKeptValue, WorkflowKeptValueClearRequest, WorkflowKeptValueClearResponse,
    WorkflowKeptValueRevisionId,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    optional_text_column, returned_parsed, text_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

use crate::definitions::library::{created_definition_statement, definition_was_created};
use crate::definitions::store::cleanup::CleanupRequests;
use crate::engine::ports::{PortError, StepPayloadArtifacts};
use crate::not_found::WorkflowNotFound;

/// The statements the store's reads run: a workflow's kept values.
pub const WORKFLOW_KEPT_VALUE_STORE_STATEMENT_CAPACITY: usize = 1;

const SELECT_KEPT_VALUES_SQL: &str = "SELECT key, value_json, artifact_id, kept_by_run_id,
    updated_at, kept_revision_id
  FROM workflow_node_state WHERE definition_id = @definition_id AND node_id = '' ORDER BY key";

// A kept value replaces the one its name held, whichever run kept that. A deleted workflow keeps
// nothing and refuses nothing, so a late step of its run still commits its turn; the WHERE also
// keeps SQLite from reading the conflict clause as a join's.
const UPSERT_KEPT_VALUE_SQL: &str = "INSERT INTO workflow_node_state
    (definition_id, node_id, key, value_json, artifact_id, kept_by_run_id, updated_at,
     kept_revision_id)
  SELECT @definition_id, '', @key, @value_json, @artifact_id, @kept_by_run_id, @updated_at,
         @revision_id
  WHERE EXISTS (
    SELECT 1 FROM workflow_definitions WHERE id = @definition_id AND deleted_at IS NULL
  )
  ON CONFLICT (definition_id, node_id, key) DO UPDATE SET
    value_json = excluded.value_json,
    artifact_id = excluded.artifact_id,
    kept_by_run_id = excluded.kept_by_run_id,
    kept_revision_id = excluded.kept_revision_id,
    updated_at = excluded.updated_at";

// Both sides are compact JSON arrays of lowercase UUIDs in the same name order. A replacement
// by the same run at the same instant still changes the revision of that name.
const REVIEWED_SET_SQL: &str = "SELECT 1 WHERE @expected = (
  SELECT json_group_array(kept_revision_id ORDER BY key)
    FROM workflow_node_state WHERE definition_id = @definition_id AND node_id = ''
)";

const DELETE_KEPT_VALUES_SQL: &str =
    "DELETE FROM workflow_node_state WHERE definition_id = @definition_id AND node_id = ''";

// A clear or delete retains the artifact IDs in the same transaction that drops their names.
const RETIRE_KEPT_ARTIFACTS_SQL: &str = "INSERT INTO workflow_definition_removals
    (definition_id, artifact_id, kept_by_run_id)
  SELECT definition_id, artifact_id, kept_by_run_id FROM workflow_node_state
  WHERE definition_id = @definition_id AND node_id = '' AND artifact_id IS NOT NULL";

/// Why kept values were not read or cleared.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WorkflowKeptValueError {
    /// The workflow is not in the library, or for a clear was never created
    /// (`workflow.definition.notFound`).
    #[error(transparent)]
    NotFound(#[from] WorkflowNotFound),
    /// The reviewed set no longer matches the values a clear would remove.
    #[error("Kept values changed. Review them before clearing.")]
    Changed,
    /// The writer did not keep the write.
    #[error("the kept values' write was not kept")]
    Write(#[from] WriteError),
    /// SQLite refused the read, or a stored value did not read as its type.
    #[error("a read of a workflow's kept values failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's blocking task did not
    /// finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The payload store did not answer the artifact a value above the inline cap is kept in.
    #[error("a kept value's artifact could not be read")]
    Payload(#[source] PortError),
    /// A kept value's artifact does not hold the one item it was written as.
    #[error("a kept value's artifact does not read as its one item")]
    PayloadItem(#[source] serde_json::Error),
}

/// The statements of a write that drops kept values: the read of the artifacts the dropped values
/// name, first, then the statements that drop them.
#[derive(Debug)]
pub(crate) struct KeptValueWrite {
    /// The statements, in write order.
    pub(crate) statements: Vec<WriteStatement>,
    /// Where among `statements` the results name the artifacts no row names once the write commits.
    pub(crate) reads: KeptArtifactReads,
}

/// Where a write's statement results name the kept-value artifacts no row names once it commits:
/// each read of the artifacts its dropped values name, and each keep of a value in a new artifact,
/// whose row a deleted workflow does not take. Indices count among the write's statements.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct KeptArtifactReads {
    dropped_reads: Vec<usize>,
    kept_artifacts: Vec<(usize, ArtifactId)>,
}

/// Reads and clears a workflow's kept values, reading through the daemon's read pool, writing
/// through its writer and resolving a value kept as an artifact through the payload store.
pub(crate) struct WorkflowKeptValueStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    payloads: Arc<dyn StepPayloadArtifacts>,
}

impl KeptArtifactReads {
    /// Adds `reads`, whose indices count from a statement placed at `offset` in this write.
    pub(crate) fn extend_at(&mut self, offset: usize, reads: KeptArtifactReads) {
        self.dropped_reads
            .extend(reads.dropped_reads.into_iter().map(|read| offset + read));
        self.kept_artifacts.extend(
            reads
                .kept_artifacts
                .into_iter()
                .map(|(keep, artifact_id)| (offset + keep, artifact_id)),
        );
    }

    /// The artifacts the committed write's `results` leave no row naming: each one a dropped
    /// value named, and each one a value was written to whose row was not kept.
    pub(crate) fn unnamed_artifact_ids(&self, results: &[StatementResult]) -> Vec<ArtifactId> {
        let unkept = self
            .kept_artifacts
            .iter()
            .filter(|(keep, _)| results[*keep].row_count == 0)
            .map(|(_, artifact_id)| *artifact_id);
        self.dropped_reads
            .iter()
            .flat_map(|&read| dropped_artifact_ids(&results[read]))
            .chain(unkept)
            .collect()
    }
}

/// The statements that delete every value a workflow keeps, for a clear or a delete to run in
/// its write.
pub(crate) fn clear_kept_values_statements(
    definition_id: WorkflowDefinitionId,
) -> [WriteStatement; 2] {
    [RETIRE_KEPT_ARTIFACTS_SQL, DELETE_KEPT_VALUES_SQL].map(|sql| WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![text_binding(
            "@definition_id",
            definition_id.text().as_str(),
        )]),
        expected_row_count: None,
    })
}

// The artifact each replaced value named before the write.
fn dropped_artifact_ids(result: &StatementResult) -> Vec<ArtifactId> {
    result
        .rows
        .iter()
        .map(|row| {
            returned_parsed(row, 0, ArtifactId::new)
                .expect("the read answers each dropped value's artifact id, stored whole")
        })
        .collect()
}

/// Deletes through `payloads` each of `ids`, artifacts no record names any longer, such as those of
/// values a committed write dropped, and answers each one that could not be deleted beside its
/// error, for the caller to record or report; the write that unnamed them stands either way.
pub(crate) async fn remove_dropped(
    payloads: &dyn StepPayloadArtifacts,
    ids: &[ArtifactId],
) -> Vec<(ArtifactId, PortError)> {
    let mut left_behind = Vec::new();
    for artifact_id in ids {
        if let Err(removal) = payloads.delete(artifact_id, None).await {
            left_behind.push((*artifact_id, removal));
        }
    }
    left_behind
}

/// The write that keeps each of `values`, by name, for the workflow `definition_id` from the run
/// `run_id` at `kept_at`, each replacing the value its name held, after the read of the artifacts
/// the replaced values name; a value above the inline cap is passed as the JSON of its payload
/// reference beside the artifact it names. `None` for no value. A deleted workflow keeps none of
/// them, and none refuses the write it rides.
pub(crate) fn kept_value_statements<'value>(
    definition_id: WorkflowDefinitionId,
    run_id: WorkflowRunId,
    values: impl IntoIterator<Item = (&'value str, &'value Value, Option<ArtifactId>)>,
    kept_at: &WireInstant,
) -> Option<KeptValueWrite> {
    let values: Vec<(&str, &Value, Option<ArtifactId>)> = values.into_iter().collect();
    if values.is_empty() {
        return None;
    }
    let names: Vec<&str> = values.iter().map(|(name, _, _)| *name).collect();
    // Each keep follows the read, so the one at `place` is statement `place + 1`.
    let kept_artifacts = values
        .iter()
        .zip(1..)
        .filter_map(|((_, _, artifact_id), keep)| {
            artifact_id.map(|artifact_id| (keep, artifact_id))
        })
        .collect();
    let definition_text = definition_id.text();
    let run_text = run_id.text();
    let mut statements = vec![WriteStatement {
        sql: Cow::Borrowed(
            "SELECT artifact_id FROM workflow_node_state
            WHERE definition_id = @definition_id AND node_id = '' AND artifact_id IS NOT NULL
              AND key IN (SELECT value FROM json_each(@keys))",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@definition_id", definition_text.as_str()),
            json_list_binding("@keys", &names),
        ]),
        expected_row_count: None,
    }];
    statements.extend(
        values
            .into_iter()
            .map(|(name, value, artifact_id)| WriteStatement {
                sql: Cow::Borrowed(UPSERT_KEPT_VALUE_SQL),
                bindings: StatementBindings::Named(vec![
                    text_binding("@definition_id", definition_text.as_str()),
                    text_binding("@key", name),
                    (
                        Cow::Borrowed("@revision_id"),
                        SqlValue::Text(mint_uuid_v7().to_string()),
                    ),
                    (
                        Cow::Borrowed("@value_json"),
                        SqlValue::Text(value.to_string()),
                    ),
                    (
                        Cow::Borrowed("@artifact_id"),
                        artifact_id.map_or(SqlValue::Null, |artifact_id| {
                            SqlValue::Text(artifact_id.to_string())
                        }),
                    ),
                    text_binding("@kept_by_run_id", run_text.as_str()),
                    text_binding("@updated_at", kept_at.as_str()),
                ]),
                expected_row_count: None,
            }),
    );
    Some(KeptValueWrite {
        statements,
        reads: KeptArtifactReads {
            dropped_reads: vec![0],
            kept_artifacts,
        },
    })
}

impl WorkflowKeptValueStore {
    /// The store reading through `pool`, writing through `writer` and reading kept artifacts
    /// through `payloads`.
    pub(crate) fn new(
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        payloads: Arc<dyn StepPayloadArtifacts>,
    ) -> Self {
        Self {
            pool,
            writer,
            payloads,
        }
    }

    /// Every value the workflow keeps, by name, each kept as an artifact read back to its value.
    /// A run may replace a value and remove its artifact between the read of the rows and the read
    /// of the artifact, so an artifact that does not read sends the read round once more. Fails
    /// with [`WorkflowKeptValueError::Database`] or [`WorkflowKeptValueError::Pool`] when the read
    /// does, and with [`WorkflowKeptValueError::Payload`] or
    /// [`WorkflowKeptValueError::PayloadItem`] when an artifact does not read.
    pub(crate) async fn read(
        &self,
        definition_id: WorkflowDefinitionId,
    ) -> Result<Vec<WorkflowKeptValue>, WorkflowKeptValueError> {
        match self.read_once(definition_id).await {
            Err(WorkflowKeptValueError::Payload(_)) => self.read_once(definition_id).await,
            read => read,
        }
    }

    // The workflow's kept values as its rows stand now, each kept as an artifact read back.
    async fn read_once(
        &self,
        definition_id: WorkflowDefinitionId,
    ) -> Result<Vec<WorkflowKeptValue>, WorkflowKeptValueError> {
        let rows = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let rows = read_kept_values(connection, definition_id)?;
                if rows.is_empty() && !definition_was_created(connection, definition_id)? {
                    return Err(WorkflowNotFound::Definition { definition_id }.into());
                }
                Ok::<_, WorkflowKeptValueError>(rows)
            })
            .await?;
        let mut kept_values = Vec::with_capacity(rows.len());
        for (mut kept_value, artifact_id) in rows {
            if let Some(artifact_id) = artifact_id {
                let bytes = self
                    .payloads
                    .read(&artifact_id)
                    .await
                    .map_err(WorkflowKeptValueError::Payload)?;
                let [item] = serde_json::from_slice::<[WorkflowItem; 1]>(&bytes)
                    .map_err(WorkflowKeptValueError::PayloadItem)?;
                kept_value.value = item.json;
            }
            kept_values.push(kept_value);
        }
        Ok(kept_values)
    }

    /// Checks the confirmed revisions before retiring any artifacts or deleting any values.
    /// The writer rolls back the entire clear if either guard fails.
    pub(crate) async fn clear(
        &self,
        request: &WorkflowKeptValueClearRequest,
        cleanup: &CleanupRequests,
    ) -> Result<WorkflowKeptValueClearResponse, WorkflowKeptValueError> {
        let definition_id = request.definition_id;
        let reviewed = WriteStatement {
            sql: Cow::Borrowed(REVIEWED_SET_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@definition_id", definition_id.text().as_str()),
                json_list_binding("@expected", &request.expected_revision_ids),
            ]),
            expected_row_count: Some(1),
        };
        let mut statements = vec![created_definition_statement(definition_id), reviewed];
        statements.extend(clear_kept_values_statements(definition_id));
        let results = match self
            .writer
            .write_then(statements, cleanup.on_commit())
            .await
        {
            Ok(results) => results,
            Err(WriteError::Refused {
                statement_index: 0, ..
            }) => {
                return Err(WorkflowNotFound::Definition { definition_id }.into());
            }
            Err(WriteError::Refused {
                statement_index: 1, ..
            }) => {
                return Err(WorkflowKeptValueError::Changed);
            }
            Err(error) => return Err(error.into()),
        };
        let deleted = results.last().expect("the clear ends with the deletion");
        Ok(WorkflowKeptValueClearResponse {
            definition_id,
            cleared_count: SafeInt::from_usize(deleted.row_count),
        })
    }
}

// Each value the workflow keeps as its row stores it, beside the artifact it is kept in, if any.
fn read_kept_values(
    connection: &Connection,
    definition_id: WorkflowDefinitionId,
) -> rusqlite::Result<Vec<(WorkflowKeptValue, Option<ArtifactId>)>> {
    let mut statement = connection.prepare_cached(SELECT_KEPT_VALUES_SQL)?;
    let rows = statement.query_map(
        named_params! { "@definition_id": definition_id.text().as_str() },
        |row| {
            let artifact_id = optional_text_column(row, 2, |text| ArtifactId::new(&text))?;
            Ok((
                WorkflowKeptValue {
                    revision_id: text_column(row, 5, |id| WorkflowKeptValueRevisionId::new(&id))?,
                    name: row.get(0)?,
                    value: text_column(row, 1, |text| serde_json::from_str(&text))?,
                    kept_by_run_id: text_column(row, 3, |text| WorkflowRunId::new(&text))?,
                    kept_at: text_column(row, 4, WireInstant::try_from)?,
                },
                artifact_id,
            ))
        },
    )?;
    rows.collect()
}

impl From<WorkflowKeptValueError> for HandlerError {
    /// Missing workflows and stale confirmations are refusals. Storage failures are faults.
    fn from(error: WorkflowKeptValueError) -> Self {
        match error {
            WorkflowKeptValueError::NotFound(not_found) => Self::Refused(not_found.into()),
            WorkflowKeptValueError::Changed => Self::Refused(DomainError::new(
                error.to_string(),
                RefusalCode::WorkflowKeptValueChanged,
            )),
            fault @ (WorkflowKeptValueError::Write(_)
            | WorkflowKeptValueError::Database(_)
            | WorkflowKeptValueError::Pool(_)
            | WorkflowKeptValueError::Payload(_)
            | WorkflowKeptValueError::PayloadItem(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::Value;
    use sidekicks_contracts::artifacts::id::ArtifactId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
    use sidekicks_contracts::workflow::run::id::WorkflowRunId;
    use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};

    use super::{
        CleanupRequests, WORKFLOW_KEPT_VALUE_STORE_STATEMENT_CAPACITY,
        WorkflowKeptValueClearRequest, WorkflowKeptValueStore, kept_value_statements,
        remove_dropped,
    };
    use crate::engine::ports::StepPayloadArtifacts;
    use crate::engine::ports::kept_payloads::KeptPayloads;
    use crate::schema::schema_parts;
    use crate::test_rows::insert_workflow_version;

    const DEFINITION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e70";
    const VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e71";
    const RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e72";

    /// A workflow's kept values over a test database, written through its writer, with the
    /// payload store their artifacts are deleted through.
    struct KeptHarness {
        database: TestDatabase,
        writer: Arc<DatabaseWriter>,
        payloads: Arc<KeptPayloads>,
        store: WorkflowKeptValueStore,
    }

    impl KeptHarness {
        async fn new() -> Self {
            let database = TestDatabase::new(schema_parts());
            let writer = Arc::new(
                DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                    .await
                    .expect("the writer opens the test database"),
            );
            insert_workflow_version(&database.reader(), DEFINITION_ID, VERSION_ID, "Nightly");
            let payloads = Arc::new(KeptPayloads::default());
            let store = WorkflowKeptValueStore::new(
                Arc::new(DatabaseReadPool::new(
                    database.path(),
                    WORKFLOW_KEPT_VALUE_STORE_STATEMENT_CAPACITY,
                )),
                Arc::clone(&writer),
                Arc::clone(&payloads) as Arc<dyn StepPayloadArtifacts>,
            );
            Self {
                database,
                writer,
                payloads,
                store,
            }
        }

        /// Keeps each of `values` in one write, each beside the artifact it is kept in, if any,
        /// then deletes the artifacts the write left unnamed.
        async fn write(&self, values: &[(&str, Value, Option<ArtifactId>)]) {
            let write = kept_value_statements(
                definition_id(),
                WorkflowRunId::new(RUN_ID).expect("the test's run id"),
                values
                    .iter()
                    .map(|(name, value, artifact_id)| (*name, value, *artifact_id)),
                &WireInstant::now(),
            )
            .expect("a kept value writes");
            let results = self
                .writer
                .write(write.statements)
                .await
                .expect("the kept values commit");
            let left_behind =
                remove_dropped(&*self.payloads, &write.reads.unnamed_artifact_ids(&results)).await;
            assert!(left_behind.is_empty());
        }
    }

    fn definition_id() -> WorkflowDefinitionId {
        WorkflowDefinitionId::new(DEFINITION_ID).expect("the test's definition id")
    }

    /// The JSON of a payload reference to the one-item artifact `artifact_id`.
    fn artifact_reference(artifact_id: ArtifactId) -> Value {
        serde_json::to_value(WorkflowPayloadRef::Artifact {
            artifact_id,
            size_bytes: SafeInt::new(70_000).expect("a size"),
            item_count: SafeInt::new(1).expect("a count"),
        })
        .expect("a payload ref writes as JSON")
    }

    /// A value kept inline that has a payload reference's shape is workflow data: replacing it
    /// deletes no artifact, and the read answers it as it was kept. Mutation: tell a kept artifact
    /// by the value's shape (the replace deletes the artifact the data names, and the read tries
    /// to resolve it).
    #[tokio::test]
    async fn an_inline_value_shaped_like_a_reference_names_no_artifact() {
        let harness = KeptHarness::new().await;
        let named = ArtifactId::try_from(mint_uuid_v7()).expect("a minted UUID");
        let data = artifact_reference(named);
        harness.write(&[("body", data.clone(), None)]).await;

        let read = harness
            .store
            .read(definition_id())
            .await
            .expect("the values read");
        assert_eq!(
            read.into_iter()
                .map(|kept| kept.value.0)
                .collect::<Vec<_>>(),
            [data]
        );
        harness.write(&[("body", Value::Null, None)]).await;
        assert_eq!(harness.payloads.deletes(), []);
        harness
            .write(&[("body", artifact_reference(named), None)])
            .await;

        let cleanup = CleanupRequests::default();
        let reviewed = harness
            .store
            .read(definition_id())
            .await
            .expect("the values read");
        let request = WorkflowKeptValueClearRequest {
            definition_id: definition_id(),
            expected_revision_ids: reviewed.iter().map(|row| row.revision_id).collect(),
        };
        let cleared = harness
            .store
            .clear(&request, &cleanup)
            .await
            .expect("the inline value is cleared");
        assert_eq!(cleared.cleared_count.get(), 1);
        let packages = crate::packages::test_packages(
            harness
                .database
                .path()
                .parent()
                .expect("the database folder")
                .to_owned(),
        );
        cleanup
            .drain(
                0,
                &harness.store.pool,
                &harness.writer,
                &*harness.payloads,
                &packages,
            )
            .await;
        assert_eq!(harness.payloads.deletes(), []);
    }
}
