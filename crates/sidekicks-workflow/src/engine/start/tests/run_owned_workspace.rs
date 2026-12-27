//! A start naming a project from a chat: the run works in a workspace of its own on that project's
//! folder, which the chat's reads leave out, which its ending archives and its delete removes.

use std::path::PathBuf;

use super::{Fixture, REPOSITORY_MOUNT_ID, TestSession, body, joins_root, runs_folders, start};
use crate::engine::start::{WorkflowStartArrival, WorkflowStartOutcome};
use serde_json::json;
use sidekicks_contracts::daemon::config::WorkflowChainAskAfterRuns;
use sidekicks_contracts::project::ProjectId;

/// A chat start naming a project that is held on its chain is held before it binds a workspace, so
/// it leaves no workspace, no branch context and no workspace event behind. Mutations: the held
/// start's workspace left in place; the hold read after the binding, which logs its workspace
/// events.
#[tokio::test]
async fn a_held_start_naming_a_project_leaves_no_workspace() {
    let fixture = Fixture::new(
        &body(None, &json!([])),
        TestSession::WithoutFolder,
        WorkflowChainAskAfterRuns::new(25),
    )
    .await;
    fixture.store_chain_root(25);
    let mut request = start(WorkflowStartArrival::Person, joins_root(), Vec::new());
    request.project_id = Some(project_id());

    let outcome = fixture.starter.start(request, None).await;

    assert!(matches!(
        outcome,
        Ok(WorkflowStartOutcome::HeldOnChain { .. })
    ));
    assert_eq!(fixture.count("SELECT COUNT(*) FROM workspaces"), 0);
    assert_eq!(fixture.count("SELECT COUNT(*) FROM branch_contexts"), 0);
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM session_events WHERE type LIKE 'workspace.%'"),
        0
    );
    assert_eq!(runs_folders(&fixture.data_folder()), Vec::<PathBuf>::new());
}
fn project_id() -> ProjectId {
    ProjectId::new(REPOSITORY_MOUNT_ID).expect("the project's id")
}
