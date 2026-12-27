//! A chain's count and a run's Keep mark rebuilt from the log as the live writes left them, the
//! chain's first run in the joining run's session or in another; a deleted run left out, and a run
//! started past the point a rebuild reads to left out though a form draft names it.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::workflow::run::trigger::WorkflowRunChainPlace;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::events::log_service::EVENT_LOG_STATEMENT_CAPACITY;

use super::{Fixture, TestSession, body, start, started};
use crate::engine::start::WorkflowStartArrival;
use crate::runs::deletion::{WORKFLOW_RUN_DELETION_STATEMENT_CAPACITY, WorkflowRunDeletion};
use crate::test_rows::{TEST_SESSION_ID, rebuild_workflow_runs, session_run_rows};

/// A deleted run stays out of a rebuild, and a rebuild that reads the log only up to a point, as
/// recovery's through a session's last good point does, leaves out a run started past it with the
/// form draft that kept its row through the clear, so the tables read as the log did at that
/// point. Mutations: the fold skipping `workflow.run.deleted` (the deleted run comes back); no
/// close (the later run keeps its row, with no step, and its draft).
#[tokio::test]
async fn a_deleted_run_and_a_run_past_the_rebuilds_end_are_left_out() {
    let fixture = Fixture::new(&body(None, &json!([])), TestSession::WithoutFolder, None).await;
    let first_start = || {
        start(
            WorkflowStartArrival::Person,
            WorkflowRunChainPlace::Starts {},
            Vec::new(),
        )
    };
    let deleted = started(fixture.starter.start(first_start(), None).await)
        .scope
        .run_id;
    fixture
        .rows
        .execute(
            "UPDATE workflow_runs SET status = 'succeeded', finished_at = started_at WHERE id = ?1",
            [deleted.text().as_str()],
        )
        .expect("the test ends the run it deletes");
    let pool = Arc::new(DatabaseReadPool::new(
        fixture.roots.database.path(),
        EVENT_LOG_STATEMENT_CAPACITY + WORKFLOW_RUN_DELETION_STATEMENT_CAPACITY,
    ));
    let deletion = WorkflowRunDeletion::new(
        pool,
        Arc::clone(&fixture.roots.log.writer),
        Arc::clone(&fixture.roots.log.service),
        fixture.starter.data_folder.clone(),
        crate::runs::deletion::test_packing(),
        Arc::new(crate::engine::ports::RefusingPorts),
    );
    deletion
        .delete(deleted)
        .await
        .expect("the ended run is deleted");
    started(fixture.starter.start(first_start(), None).await);
    let through = u64::try_from(fixture.count(&format!(
        "SELECT MAX(sequence) FROM session_events WHERE session_id = '{TEST_SESSION_ID}'"
    )))
    .expect("a sequence is never negative");
    let at_that_point = session_run_rows(&fixture.rows, TEST_SESSION_ID);
    let later = started(fixture.starter.start(first_start(), None).await)
        .scope
        .run_id;
    fixture
        .rows
        .execute(
            "INSERT INTO human_phase_form_state (id, workflow_run_id, node_id, created_at, \
             updated_at) VALUES ('draft', ?1, 'form', '2026-10-02T00:00:00.000Z', \
             '2026-10-02T00:00:00.000Z')",
            [later.text().as_str()],
        )
        .expect("the test stores a draft naming the later run");

    rebuild_workflow_runs(&fixture.rows, TEST_SESSION_ID, None);
    rebuild_workflow_runs(&fixture.rows, TEST_SESSION_ID, Some(through));

    assert_eq!(
        fixture.count(&format!(
            "SELECT COUNT(*) FROM workflow_runs WHERE id = '{}'",
            deleted.text().as_str()
        )),
        0
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM human_phase_form_state"),
        0
    );
    let without_later: Vec<_> = session_run_rows(&fixture.rows, TEST_SESSION_ID);
    assert_eq!(without_later, at_that_point);
}
