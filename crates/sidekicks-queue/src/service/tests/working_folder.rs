//! A person's send to a session whose working folder is lost: its worktree folder and its branch
//! both gone, which the send's own check refuses before anything of it is written.

use rusqlite::params;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::real_path;
use sidekicks_provider::driver::contract::MockProviderDriver;
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::git::process::test_repository::{git_in, make_test_repository};
use sidekicks_workspace::lost_folder::LostFolderError;
use sidekicks_workspace::test_rows::project_and_mount_rows;

use super::fixture;
use crate::error::QueueError;

// A session whose own worktree folder was deleted and whose branch no longer stands is refused
// `session.worktree.branchGone` at the send, naming the branch and the project's own folder, and
// nothing of the send is written: no message, no run, no event. Killed by letting the send through
// to the queue, or by refusing it with another cause.
#[tokio::test]
async fn a_send_to_a_tree_whose_folder_and_branch_are_gone_is_refused_writing_nothing() {
    let fixture = fixture(MockProviderDriver::new()).await;
    let scratch = tempfile::tempdir().expect("the test makes a scratch folder");
    let scratch_root = real_path(scratch.path()).expect("the scratch folder resolves");
    let git = test_git_runner();
    let repository = make_test_repository(&git, &scratch_root, "app").await;
    let tree_folder = scratch_root.join("fix-parser");
    let tree = tree_folder.to_string_lossy();
    git_in(
        &git,
        &repository,
        &["worktree", "add", "-b", "fix-parser", &tree],
    )
    .await;
    let registration =
        sidekicks_workspace::test_rows::worktree_registration(&git, &tree_folder).await;
    git_in(&git, &repository, &["worktree", "remove", &tree]).await;
    git_in(&git, &repository, &["branch", "-d", "fix-parser"]).await;
    let mount_id = mint_uuid_v7().to_string();
    let rows = fixture.database.reader();
    for row in project_and_mount_rows(&mount_id, None) {
        rows.execute_batch(&row)
            .expect("the project and its mount are stored");
    }
    rows.execute(
        "UPDATE repo_mounts SET local_path = ?1, canonical_root = ?1,
         metadata = json_object('commonDir', ?3) WHERE id = ?2",
        params![
            repository.to_string_lossy(),
            mount_id,
            repository.join(".git").to_string_lossy()
        ],
    )
    .expect("the mount points at the repository");
    let tree_id = mint_uuid_v7().to_string();
    rows.execute(
        "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, fs_root, state,
         metadata, created_at, updated_at) VALUES (?1, ?2, ?3, 'provisionedWorktree', ?4, 'ready',
         json_object('checkoutRoot', ?4, 'checkoutWorktreeId', ?5),
         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        params![
            mint_uuid_v7().to_string(),
            fixture.session_id.text().as_str(),
            mount_id,
            tree_folder.to_string_lossy(),
            tree_id,
        ],
    )
    .expect("the session's workspace is stored");
    rows.execute(
        "INSERT INTO worktrees (id, repo_mount_id, created_by_session_id, branch_name, base_ref, \
         fs_root, state, created_at, updated_at, git_registration)
         VALUES (?1, ?2, ?3, 'fix-parser', 'main', ?4, 'ready',
         '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', ?5)",
        params![
            tree_id,
            mount_id,
            fixture.session_id.text().as_str(),
            tree_folder.to_string_lossy(),
            registration,
        ],
    )
    .expect("the session's tree is stored");
    let count_runs = || -> i64 {
        rows.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0))
            .expect("the test counts the runs")
    };
    let (items, runs, events) = (
        fixture.count_items(),
        count_runs(),
        fixture.count_events(None, None),
    );

    let (code, detail) = match fixture.send().await {
        Err(QueueError::LostFolder(LostFolderError::Refused(DomainError {
            code, detail, ..
        }))) => (code, detail),
        other => panic!("the send is refused for its lost folder, got {other:?}"),
    };
    assert_eq!(code, RefusalCode::SessionWorktreeBranchGone);
    assert_eq!(
        detail.map(|detail| serde_json::Value::Object(*detail)),
        Some(json!({
            "sessionId": fixture.session_id.text().as_str(),
            "branch": "fix-parser",
            "path": repository.to_string_lossy(),
        })),
    );
    assert_eq!(
        (
            fixture.count_items(),
            count_runs(),
            fixture.count_events(None, None)
        ),
        (items, runs, events),
        "the refused send writes no message, run or event",
    );
}
