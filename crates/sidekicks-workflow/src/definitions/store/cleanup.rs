//! Library edits record cleanup in their own transaction. The engine processes one page at a
//! time, leaving failed requests for recovery without repeating the edit.

use std::borrow::Cow;
use std::error::Error;
use std::sync::{Arc, LazyLock};

use rusqlite::Row;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_value, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::database::writer::{CommitHook, DatabaseWriter};
use tokio::sync::Notify;

use crate::engine::ports::{PortError, StepPayloadArtifacts};
use crate::packages::CodePackages;

const PAGE_SIZE: usize = 64;

const REFRESH_POSITION: &str = "ON CONFLICT(definition_id) WHERE artifact_id IS NULL
    DO UPDATE SET position = excluded.position";

static RECONNECT: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO workflow_definition_removals (definition_id)
         {} {REFRESH_POSITION}",
        CodePackages::retired_definitions_sql()
    )
});

enum Removal {
    Prune(WorkflowDefinitionId),
    Artifact(ArtifactId, WorkflowRunId),
}

/// Wakes the engine for committed edits, including a write whose caller stopped waiting.
#[derive(Clone, Default)]
pub(crate) struct CleanupRequests {
    /// One pending wake covers every committed request until the next page is read.
    pub(crate) ready: Arc<Notify>,
}

impl CleanupRequests {
    /// Notify only after commit, coalescing concurrent writes into one wake.
    pub(crate) fn on_commit(&self) -> CommitHook {
        let ready = Arc::clone(&self.ready);
        Box::new(move |_| ready.notify_one())
    }

    /// A guest can have stopped while a run still pinned an old version. Revisit only
    /// registered installations on connected guests, including after a host restart.
    pub(crate) async fn reconnect(&self, writer: &DatabaseWriter, places: &[WslPlace]) {
        let names: Vec<_> = places.iter().map(|place| place.distro.as_str()).collect();
        let request = WriteStatement {
            sql: Cow::Borrowed(&RECONNECT),
            bindings: StatementBindings::Positional(vec![json_list_value(&names)]),
            expected_row_count: None,
        };
        if let Err(error) = writer.write_then(vec![request], self.on_commit()).await {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "could not resume guest workflow package cleanup"
            );
        }
    }

    /// Try one page once, returning the last position examined even when some removals failed.
    /// A newer prune replaces the previous position and survives its completion.
    pub(crate) async fn drain(
        &self,
        after: i64,
        pool: &DatabaseReadPool,
        writer: &DatabaseWriter,
        payloads: &dyn StepPayloadArtifacts,
        packages: &CodePackages,
    ) -> i64 {
        let page = pool
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(
                    "SELECT position, definition_id, artifact_id, kept_by_run_id
                       FROM workflow_definition_removals
                      WHERE position > ?1 ORDER BY position LIMIT ?2",
                )?;
                let rows = statement.query_map((after, PAGE_SIZE), |row| {
                    Ok((row.get::<_, i64>(0)?, Removal::read(row)))
                })?;
                Ok::<_, PortError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await;
        let actions = match page {
            Ok(actions) => actions,
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "reading pending workflow cleanup failed"
                );
                return after;
            }
        };
        let full = actions.len() == PAGE_SIZE;
        let mut examined = after;
        let mut completed = Vec::new();
        for (position, action) in actions {
            examined = position;
            let result = match action {
                Ok(Removal::Artifact(id, run)) => payloads.delete(&id, Some(run)).await,
                Ok(Removal::Prune(definition)) => packages.prune(pool, writer, definition).await,
                Err(error) => Err(error.into()),
            };
            match result {
                Ok(()) => completed.push(position),
                Err(error) => tracing::warn!(
                    position,
                    error = &*error as &(dyn Error + 'static),
                    "workflow cleanup remains pending"
                ),
            }
        }
        if !completed.is_empty() {
            let statement = WriteStatement {
                sql: Cow::Borrowed(
                    "DELETE FROM workflow_definition_removals
                      WHERE position IN (SELECT value FROM json_each(?))",
                ),
                bindings: StatementBindings::Positional(vec![json_list_value(&completed)]),
                expected_row_count: None,
            };
            if let Err(error) = writer.write(vec![statement]).await {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "recording completed workflow cleanup failed"
                );
            }
        }
        if full {
            self.ready.notify_one();
        }
        examined
    }
}

impl Removal {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        let definition = text_column(row, 1, |id| WorkflowDefinitionId::new(&id))?;
        let Some(artifact) = optional_text_column(row, 2, |id| ArtifactId::new(&id))? else {
            return Ok(Self::Prune(definition));
        };
        Ok(Self::Artifact(
            artifact,
            text_column(row, 3, |id| WorkflowRunId::new(&id))?,
        ))
    }
}

/// A save that changed neither body nor locks did not insert the proposed version.
pub(super) fn prune_statement(
    definition: WorkflowDefinitionId,
    proposed: Option<WorkflowVersionId>,
) -> WriteStatement {
    let version = proposed.map(|id| id.text());
    WriteStatement {
        sql: Cow::Owned(format!(
            "INSERT INTO workflow_definition_removals (definition_id)
             SELECT @definition WHERE @version IS NULL OR EXISTS (
                 SELECT 1 FROM workflow_versions
                 WHERE definition_id = @definition AND id = @version)
             {REFRESH_POSITION}"
        )),
        bindings: StatementBindings::Named(vec![
            text_binding("@definition", definition.text().as_str()),
            nullable_text_binding("@version", version.as_ref().map(UuidText::as_str)),
        ]),
        expected_row_count: None,
    }
}
