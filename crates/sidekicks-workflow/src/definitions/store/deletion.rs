//! Soft deletion retains versions pinned by runs and schedules cleanup with the edit.

use std::borrow::Cow;

use rusqlite::types::Value;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::methods::WorkflowDefinitionDeleteResponse;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::writer::WriteError;

use super::cleanup;
use super::{WorkflowDefinitionStore, WorkflowDefinitionStoreError, retire_webhook};
use crate::definitions::drafts::clear_workflow_draft_statement;
use crate::definitions::kept_values::clear_kept_values_statements;
use crate::not_found::WorkflowNotFound;

const SOFT_DELETE_SQL: &str = "UPDATE workflow_definitions SET deleted_at = @at, updated_at = @at
  WHERE id = @definition_id AND deleted_at IS NULL";

const COUNT_PINNED_RUNS_SQL: &str = "SELECT COUNT(*) FROM workflow_runs
  WHERE workflow_version_id IN (
    SELECT id FROM workflow_versions WHERE definition_id = @definition_id
  )";

// Position of the pinned run count after disarming, clearing values and dropping the draft.
const PINNED_RUN_COUNT_INDEX: usize = 6;

impl WorkflowDefinitionStore {
    /// Marks the workflow deleted, disarms its triggers, clears its values and draft, and queues
    /// cleanup in one write. Returns the number of runs that still read its versions.
    /// Fails if the workflow is missing or the write fails.
    pub(crate) async fn delete(
        &self,
        definition_id: WorkflowDefinitionId,
    ) -> Result<WorkflowDefinitionDeleteResponse, WorkflowDefinitionStoreError> {
        let definition_text = definition_id.text();
        let deleted_at = WireInstant::now();
        let of_definition = || {
            StatementBindings::Named(vec![text_binding(
                "@definition_id",
                definition_text.as_str(),
            )])
        };
        let mut statements = vec![WriteStatement {
            sql: Cow::Borrowed(SOFT_DELETE_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@at", deleted_at.as_str()),
                text_binding("@definition_id", definition_text.as_str()),
            ]),
            expected_row_count: Some(1),
        }];
        statements.extend(crate::triggers::disarm_statements(definition_id));
        statements.extend(clear_kept_values_statements(definition_id));
        statements.extend([
            clear_workflow_draft_statement(Some(definition_id)),
            WriteStatement {
                sql: Cow::Borrowed(COUNT_PINNED_RUNS_SQL),
                bindings: of_definition(),
                expected_row_count: None,
            },
        ]);
        statements.extend(retire_webhook(definition_id, None));
        statements.push(cleanup::prune_statement(definition_id, None));
        let publication = self.version_changes.acquire(definition_id).await;
        let result = self
            .writer
            .write_then(statements, self.cleanup.on_commit())
            .await;
        drop(publication);
        let results = match result {
            Ok(results) => results,
            Err(WriteError::Refused { .. }) => {
                return Err(WorkflowNotFound::Definition { definition_id }.into());
            }
            Err(error) => return Err(error.into()),
        };
        self.changes_for_clients.removed(definition_id);
        self.changes.send_replace(());
        let retained_run_count = match results
            .get(PINNED_RUN_COUNT_INDEX)
            .and_then(|count| count.rows.first())
            .and_then(|row| row.first())
        {
            Some(&Value::Integer(count)) => u64::try_from(count).ok().and_then(SafeInt::new),
            _ => None,
        }
        .expect("a count of rows is a safe integer");
        Ok(WorkflowDefinitionDeleteResponse {
            definition_id,
            deleted: True::default(),
            retained_run_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;
    use rusqlite::params;
    use sidekicks_contracts::artifacts::id::ArtifactId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
    use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
    use sidekicks_store::database::writer::test_file::TestDatabase;

    use crate::definitions::store::tests::{SHELL_LINE_LIMIT, open_stores};
    use crate::engine::ports::kept_payloads::KeptPayloads;
    use crate::schema::schema_parts;
    use crate::test_rows::insert_workflow_version;

    const DEFINITION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e90";
    const VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e91";
    const RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e92";

    /// The committed deletion releases the kept artifact through the engine's cleanup page.
    #[tokio::test]
    async fn a_deleted_workflows_kept_artifact_is_deleted() {
        let database = TestDatabase::new(schema_parts());
        let (store, _drafts) = open_stores(&database, SHELL_LINE_LIMIT).await;
        let payloads = KeptPayloads::default();
        let rows = database.reader();
        insert_workflow_version(&rows, DEFINITION_ID, VERSION_ID, "Nightly");
        let artifact_id =
            ArtifactId::try_from(mint_uuid_v7()).expect("a minted UUID is an artifact id");
        let reference = WorkflowPayloadRef::Artifact {
            artifact_id,
            size_bytes: SafeInt::new(70_000).expect("a size"),
            item_count: SafeInt::new(1).expect("a count"),
        };
        rows.execute(
            "INSERT INTO workflow_node_state
               (definition_id, node_id, key, value_json, artifact_id, kept_by_run_id,
                kept_revision_id, updated_at)
             VALUES (?1, '', 'report', ?2, ?3, ?4, ?5, '2026-10-02T00:00:00.000Z')",
            params![
                DEFINITION_ID,
                serde_json::to_string(&reference).expect("a payload ref writes as JSON"),
                artifact_id.to_string(),
                RUN_ID,
                mint_uuid_v7().to_string(),
            ],
        )
        .expect("the test keeps a value");

        store
            .delete(WorkflowDefinitionId::new(DEFINITION_ID).expect("the test's definition id"))
            .await
            .expect("the delete commits");
        store
            .cleanup
            .ready
            .notified()
            .now_or_never()
            .expect("the commit wakes cleanup");
        store
            .cleanup
            .drain(0, &store.pool, &store.writer, &payloads, &store.packages)
            .await;

        assert_eq!(payloads.deletes(), [artifact_id]);
    }
}
