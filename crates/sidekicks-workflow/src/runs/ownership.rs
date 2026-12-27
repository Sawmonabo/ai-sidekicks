//! Provenance for session events, file triggers and Review.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::stored_column::{optional_text_column, place_column};
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;

use super::record::run_start_sql;

static COMMAND_PLACEMENT: LazyLock<String> = LazyLock::new(|| {
    let owners = workflow_owners_sql("SELECT 1, ?1, ?2");
    format!(
        "WITH RECURSIVE {owners}
         SELECT run.chat_mount_id,
                CASE WHEN mount.id IS NULL THEN session.place ELSE mount.place END
           FROM owners JOIN workflow_runs AS run ON run.id = owners.id
           JOIN sessions AS session ON session.id = run.session_id
           LEFT JOIN run_execution_contexts AS context
             ON context.run_id = run.id AND context.released_at IS NULL
           LEFT JOIN workspaces AS workspace ON workspace.id = context.workspace_id
           LEFT JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id"
    )
});

/// Where the owning workflow runs, even before its agent has a checkpoint.
pub struct WorkflowCommandPlacement {
    /// A managed chat can become a project while the run still holds the original mount.
    pub chat_mount_id: Option<RepoMountId>,
    /// A bound run uses the mount's place. An unbound run uses the session's place.
    pub place: Option<Place>,
}

/// Looks up a workflow or one of its agents. Fails on a database or stored placement error.
pub fn command_placement(
    reader: &Connection,
    session: SessionId,
    run: RunContextKey,
) -> rusqlite::Result<Option<WorkflowCommandPlacement>> {
    reader
        .prepare_cached(&COMMAND_PLACEMENT)?
        .query_row([session.to_string(), run.to_string()], |row| {
            Ok(WorkflowCommandPlacement {
                chat_mount_id: optional_text_column(row, 0, |text| RepoMountId::new(&text))?,
                place: place_column(row, 1)?,
            })
        })
        .optional()
}

/// Walks from each (source key, session id, run id) to its workflow. A file writer's globally
/// minted id establishes its session on the first hop. UNION terminates malformed cycles.
pub(crate) fn workflow_owners_sql(origins: &str) -> String {
    // A deleted workflow leaves its opening on the session log. Its agents' parent
    // edges still point to it, even if the reader only reaches their events later.
    let started = run_start_sql("1", "lineage.session_id", "lineage.id");
    format!(
        "origins(origin, session_id, id) AS ({origins}),
         lineage(origin, session_id, id, child) AS (
            SELECT origin, session_id, id, NULL FROM origins
            UNION
            SELECT lineage.origin, agent.session_id, agent.parent_run_id, agent.run_id
              FROM lineage JOIN runs AS agent ON agent.run_id = lineage.id
             WHERE (lineage.session_id IS NULL OR agent.session_id = lineage.session_id)
               AND agent.parent_run_id IS NOT NULL
         ), lost_owners AS (
            SELECT lineage.origin FROM lineage
             WHERE lineage.child IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM workflow_runs AS run WHERE run.id = lineage.id)
               AND {started} = 1
         ), owners AS (
            SELECT lineage.origin, lineage.child, run.id, run.session_id, run.workflow_version_id,
                   run.chain_root_run_id,
                   EXISTS (SELECT 1 FROM workflow_runs AS member
                            WHERE member.chain_root_run_id = run.chain_root_run_id
                              AND member.chain_from_error = 1) AS chain_from_error
              FROM lineage JOIN workflow_runs AS run ON run.id = lineage.id
             WHERE lineage.session_id IS NULL OR run.session_id = lineage.session_id
         )"
    )
}
