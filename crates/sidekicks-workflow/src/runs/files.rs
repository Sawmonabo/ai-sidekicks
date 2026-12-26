//! File marks for Review. The hot watcher cache expires independently of these run-owned facts.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use rusqlite::{Connection, params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::git::local::DiffFileStep;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::database::writer::DatabaseWriter;

use crate::engine::ports::PortError;

// A nested helper's opening belongs to its immediate parent. Only the outermost agent has
// a workflow step in its queued event. A non-workflow edit inserts no rows.
const STORE: &str = "WITH RECURSIVE owners(id, child) AS (
    SELECT @writer, NULL
    UNION ALL
    SELECT agent.parent_run_id, agent.run_id FROM owners
      JOIN runs AS agent ON agent.run_id = owners.id WHERE agent.parent_run_id IS NOT NULL
  ), step AS MATERIALIZED (
    SELECT run.id, run.workflow_version_id, COALESCE(@node, (
        SELECT json_extract(queued.payload, '$.workflow.step.nodeId')
          FROM session_events AS queued
         WHERE queued.session_id = run.session_id AND queued.run_id = owners.child
           AND queued.type = @queued LIMIT 1
    )) AS node_id FROM owners JOIN workflow_runs AS run ON run.id = owners.id
  )
  INSERT INTO workflow_step_files (workflow_run_id, workflow_version_id, node_id, changed_at, path)
    SELECT step.id, step.workflow_version_id, step.node_id, @at, path.value
      FROM step, json_each(@paths) AS path WHERE step.node_id IS NOT NULL
  ON CONFLICT(workflow_run_id, path, changed_at) DO UPDATE SET
    workflow_version_id = excluded.workflow_version_id, node_id = excluded.node_id";

/// Records one batch while the writer's step is on the run's current version.
pub(crate) async fn record_step_files(
    writer: &DatabaseWriter,
    run: &str,
    node: Option<&WorkflowNodeId>,
    paths: &[PathBuf],
) -> Result<(), PortError> {
    if paths.is_empty() {
        return Ok(());
    }
    let statement = WriteStatement {
        sql: Cow::Borrowed(STORE),
        bindings: StatementBindings::Named(vec![
            text_binding("@writer", run),
            nullable_text_binding("@node", node.map(WorkflowNodeId::as_str)),
            text_binding("@queued", SessionEventType::AgentRunQueued.as_str()),
            text_binding("@at", WireInstant::now().as_str()),
            text_binding("@paths", &serde_json::to_string(paths)?),
        ]),
        expected_row_count: None,
    };
    writer.write(vec![statement]).await?;
    Ok(())
}

/// The latest step for each requested absolute checkout path after `from` and through
/// `through`. Query and encoding errors propagate. Names come from each step's pinned version.
pub fn read_step_files(
    connection: &Connection,
    run_id: WorkflowRunId,
    from: &WireInstant,
    through: &WireInstant,
    paths: &[Option<PathBuf>],
) -> rusqlite::Result<HashMap<OsString, DiffFileStep>> {
    let mut statement = connection.prepare_cached(
        "WITH latest AS MATERIALIZED (
            SELECT path, node_id, workflow_version_id, MAX(changed_at)
              FROM workflow_step_files WHERE workflow_run_id = ?1
               AND changed_at > ?2 AND changed_at <= ?3
               AND path IN (SELECT value FROM json_each(?4))
             GROUP BY path
        )
        SELECT latest.path, latest.node_id, json_extract(node.value, '$.name')
          FROM latest JOIN workflow_versions AS version ON version.id = latest.workflow_version_id
          JOIN json_each(version.definition_body, '$.nodes') AS node
            ON json_extract(node.value, '$.id') = latest.node_id",
    )?;
    statement
        .query_map(
            params![
                run_id.text().as_str(),
                from.as_str(),
                through.as_str(),
                serde_json::to_string(paths)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
            ],
            |row| {
                Ok((
                    OsString::from(row.get::<_, String>(0)?),
                    DiffFileStep {
                        node_id: text_column(row, 1, closed_word)?,
                        node_name: text_column(row, 2, closed_word)?,
                    },
                ))
            },
        )?
        .collect()
}
