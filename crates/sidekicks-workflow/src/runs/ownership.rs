//! Provenance for session events, file triggers and Review.

use super::record::run_start_sql;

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
