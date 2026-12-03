use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use notify::NullWatcher;
use rusqlite::params;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId};
use sidekicks_contracts::session::directory::{
    SessionWorkingFolderDisposition, SessionWorkingFolderUpdateRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_store::database::writer::test_file::test_run_id;
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_workspace::execution_root::test_fixture::{
    ExecutionRootFixture, MOUNT_ID, SESSION_ID,
};
use sidekicks_workspace::git::process::test_git_runner;
use sidekicks_workspace::git::worktree::creation::LiveRunFolderReader;
use sidekicks_workspace::git::worktree::event_emitter::WorktreeEventEmitter;
use sidekicks_workspace::git::worktree::removal::{WorktreeSessionSweep, WorktreeSweep};
use sidekicks_workspace::run_setup_gates::RunSetupGate;
use sidekicks_workspace::run_setup_gates::execution_root::context::{
    SessionRunBinder, context_statement, release_run_context_statement,
};
use sidekicks_workspace::run_setup_gates::execution_root::{
    ExecutionRootSetupGate, SessionFolderMoves,
};

use super::{SessionWorkingFolders, SessionWorkingFoldersDeps};
use crate::directory::run_activity::ProjectSessionActivityReader;
use crate::plan_holds::NoPlanHolds;
use crate::questions::schema::schema_parts;
// Far past any git call these tests make, so only an append waiting on the hold the test holds
// reaches it.
const DEADLOCK_BOUND: Duration = Duration::from_secs(60);

// Long enough for a call the test's preparation hold does not hold to finish, so one still running
// then waits on that hold.
const REACH_BOUND: Duration = Duration::from_secs(1);

// A workflow run of the session, which the run engine's runs table never holds.
const WORKFLOW_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4eb2";

/// The working folders and the run setup gate over the execution roots' fixture, its database
/// holding the runs table and its mount recording the repository's common folder.
struct Fixture {
    roots: ExecutionRootFixture,
    folders: Arc<SessionWorkingFolders<NullWatcher>>,
    gate: ExecutionRootSetupGate<NullWatcher>,
}

impl Fixture {
    async fn new() -> Self {
        let roots = ExecutionRootFixture::with(schema_parts(), test_git_runner()).await;
        let folders = Arc::new(SessionWorkingFolders::new(SessionWorkingFoldersDeps {
            reads: Arc::clone(&roots.reads),
            event_log: Arc::clone(&roots.log.service),
            writer: Arc::clone(&roots.log.writer),
            execution_roots: Arc::clone(&roots.service),
            worktree_events: Arc::new(WorktreeEventEmitter::new(Arc::clone(&roots.log.service))),
        }));
        let gate = roots.setup_gate(
            Arc::clone(&folders) as _,
            Arc::new(ProjectSessionActivityReader::new(&NoPlanHolds)),
        );
        Self {
            roots,
            folders,
            gate,
        }
    }

    /// A `boundRoot` workspace prepared `ready` at the repository.
    async fn ready_at_repository(&self) -> WorkspaceId {
        let workspace_id = self.roots.bind().await;
        self.roots
            .prepare(workspace_id, None)
            .await
            .expect("the bound folder is prepared");
        workspace_id
    }

    /// The workflow run [`WORKFLOW_RUN_ID`] of the session bound by the gate, its context written
    /// as the start's write does.
    async fn bind_workflow_run(&self) {
        let binding = self
            .gate
            .bind_session_run(session_id(), WORKFLOW_RUN_ID, "Nightly")
            .await
            .expect("the workflow run binds");
        self.roots
            .log
            .writer
            .write(vec![context_statement(&binding, &WireInstant::now())])
            .await
            .expect("the workflow run's context is written");
    }

    async fn set(&self, folder: &Path) -> SessionWorkingFolderDisposition {
        self.folders
            .set(&SessionWorkingFolderUpdateRequest {
                session_id: session_id(),
                path: wire_path(folder),
            })
            .await
            .expect("the move is taken")
            .disposition
    }

    /// Holds `folder` as the session's pending move, asked for `workspace_id`.
    fn hold_move_to(&self, folder: &Path, workspace_id: WorkspaceId) {
        self.roots
            .rows
            .execute(
                "UPDATE sessions \
                 SET pending_working_folder = ?1, pending_working_folder_workspace_id = ?2 \
                 WHERE id = ?3",
                params![
                    folder.to_string_lossy(),
                    workspace_id.text().as_str(),
                    SESSION_ID
                ],
            )
            .expect("the move is held");
    }

    fn prepared_count(&self) -> i64 {
        self.roots
            .count("SELECT count(*) FROM session_events WHERE type = 'workspace.prepared'")
    }

    fn pending(&self, session_id: &str) -> Option<String> {
        self.text(&format!(
            "SELECT pending_working_folder FROM sessions WHERE id = '{session_id}'"
        ))
    }

    fn text(&self, sql: &str) -> Option<String> {
        self.roots
            .rows
            .query_row(sql, [], |row| row.get(0))
            .expect("the test reads a row")
    }

    // Each `session.sweptToCheckout` the session's log holds, by whether it cleared a pending move.
    fn sweeps_of(&self, session_id: &str) -> Vec<bool> {
        let mut statement = self
            .roots
            .rows
            .prepare(
                "SELECT json_extract(payload, '$.pendingMoveCleared') IS NOT NULL \
                 FROM session_events WHERE session_id = ?1 AND type = 'session.sweptToCheckout' \
                 ORDER BY sequence",
            )
            .expect("the sweeps are read");
        statement
            .query_map([session_id], |row| row.get(0))
            .expect("the sweeps are read")
            .collect::<rusqlite::Result<Vec<bool>>>()
            .expect("the sweeps are read")
    }
}

fn session_id() -> SessionId {
    SessionId::new(SESSION_ID).expect("the id is a UUID")
}

fn wire_path(folder: &Path) -> FilesystemPath {
    FilesystemPath::new(folder.to_string_lossy().into_owned()).expect("a test folder is a path")
}

fn path_text(folder: &Path) -> String {
    folder.to_string_lossy().into_owned()
}

#[tokio::test]
async fn a_pending_move_applied_under_the_callers_session_hold_never_waits_on_it() {
    // Catches a plain append inside the held move: a ready workspace's move appends
    // `workspace.preparing` and `workspace.prepared`, and either would wait on the hold forever.
    let fixture = Fixture::new().await;
    let workspace_id = fixture.ready_at_repository().await;
    let feature = fixture.roots.add_tree("feature").await;
    fixture.hold_move_to(&feature, workspace_id);

    let hold = SESSION_APPEND_LOCK.acquire(session_id()).await;
    tokio::time::timeout(
        DEADLOCK_BOUND,
        fixture.folders.apply_pending(&session_id(), Some(&hold)),
    )
    .await
    .expect("the move never waits on the session hold its caller holds")
    .expect("the move lands");
    drop(hold);

    assert_eq!(
        fixture.roots.workspace(workspace_id).bound_root,
        Some(path_text(&feature))
    );
    assert_eq!(
        fixture.prepared_count(),
        2,
        "the first preparation and the move each end prepared"
    );
}

// Dies to the pending move taken before its workspace's hold, or to the live run read outside
// it: a run bound by its gate while the apply waited for that hold would have its folder moved
// under it.
#[tokio::test]
async fn a_run_bound_while_a_pending_move_waits_for_the_hold_keeps_it_pending() {
    let fixture = Fixture::new().await;
    let workspace_id = fixture.ready_at_repository().await;
    let feature = fixture.roots.add_tree("feature").await;
    fixture.hold_move_to(&feature, workspace_id);
    let gate_hold = fixture.roots.service.hold_preparation(workspace_id).await;
    let session = session_id();
    let mut apply = fixture.folders.apply_pending(&session, None);
    assert!(
        tokio::time::timeout(REACH_BOUND, &mut apply).await.is_err(),
        "the apply waits for the gate's hold"
    );
    fixture
        .roots
        .rows
        .execute(
            "INSERT INTO runs (run_id, session_id, state, run_version) \
             VALUES (?1, ?2, 'running', 1)",
            params![test_run_id().text().as_str(), SESSION_ID],
        )
        .expect("the gate's run is stored");
    drop(gate_hold);

    apply.await.expect("the apply ends");
    assert_eq!(fixture.pending(SESSION_ID), Some(path_text(&feature)));
    assert_eq!(
        fixture.roots.workspace(workspace_id).bound_root,
        Some(path_text(&fixture.roots.repository))
    );
}

// Dies to the take answering a pending move whose clear removed nothing: the second applier, which
// read the move before the first took it, would try it again and surface its failure twice.
#[tokio::test]
async fn two_appliers_of_one_pending_move_try_it_once() {
    let fixture = Fixture::new().await;
    let workspace_id = fixture.ready_at_repository().await;
    let feature = fixture.roots.add_tree("feature").await;
    fixture.hold_move_to(&feature, workspace_id);
    let first_take = fixture.folders.pending_take_pause.arm();
    let apply = |folders: Arc<SessionWorkingFolders<NullWatcher>>| {
        tokio::spawn(async move {
            folders
                .apply_pending(&session_id(), None)
                .await
                .map_err(|error| error.to_string())
        })
    };

    let first = apply(Arc::clone(&fixture.folders));
    first_take
        .reached
        .await
        .expect("the first applier takes the move under the hold");
    let mut second = apply(Arc::clone(&fixture.folders));
    assert!(
        tokio::time::timeout(REACH_BOUND, &mut second)
            .await
            .is_err(),
        "the second applier reads the move and waits for the hold"
    );
    std::fs::remove_dir_all(&feature).expect("the tree's folder is removed");
    first_take
        .release
        .send(())
        .expect("the first applier waits");

    first
        .await
        .expect("the first applier ends")
        .expect_err("the move to a removed folder fails");
    second
        .await
        .expect("the second applier ends")
        .expect("the second applier finds the move taken");
    assert_eq!(fixture.pending(SESSION_ID), None);
    assert_eq!(
        fixture.roots.workspace(workspace_id).bound_root,
        Some(path_text(&fixture.roots.repository))
    );
    assert_eq!(fixture.prepared_count(), 1, "nothing was moved");
}

/// A removed tree's sweep passes over a session whose workflow run is bound in that tree, as it
/// does an agent run's, and the run's end sweeps it back to the repository once its context is
/// released. Mutations: the sweep's bound-run test leaving out a workflow run's context, which
/// moves the session under its live run; the binder's sweep of a released run doing nothing, which
/// leaves it in the removed tree.
#[tokio::test]
async fn a_removed_trees_sweep_passes_over_a_workflow_runs_session_until_its_run_ends() {
    let fixture = Fixture::new().await;
    let workspace_id = fixture.roots.bind().await;
    fixture
        .roots
        .prepare(workspace_id, Some("feature"))
        .await
        .expect("the tree is made");
    let (worktree_id, tree): (String, String) = fixture
        .roots
        .rows
        .query_row("SELECT id, fs_root FROM worktrees", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("the tree is stored");
    let tree = PathBuf::from(tree);
    fixture.bind_workflow_run().await;
    fixture
        .roots
        .rows
        .execute(
            "UPDATE worktrees SET state = 'retired' WHERE id = ?1",
            [&worktree_id],
        )
        .expect("the tree is removed");

    fixture
        .folders
        .sweep_to_repo_root(&WorktreeSweep {
            repo_mount_id: RepoMountId::new(MOUNT_ID).expect("the id is a UUID"),
            worktree_id: WorktreeId::new(&worktree_id).expect("the id is a UUID"),
            folder: wire_path(&tree),
        })
        .await
        .expect("the sweep lands");
    assert_eq!(
        fixture.text(&format!(
            "SELECT fs_root FROM workspaces WHERE id = '{workspace_id}'"
        )),
        Some(path_text(&tree)),
        "the bound session keeps its folder"
    );
    assert_eq!(fixture.sweeps_of(SESSION_ID), Vec::<bool>::new());

    // The run's ending write releases its context, then the binder sweeps, as the engine ends it.
    fixture
        .roots
        .log
        .writer
        .write(vec![release_run_context_statement(
            WORKFLOW_RUN_ID,
            &WireInstant::now(),
        )])
        .await
        .expect("the workflow run's context is released");
    fixture
        .gate
        .sweep_released_run(session_id())
        .await
        .expect("the run's end sweeps");
    assert_eq!(
        fixture.text(&format!(
            "SELECT fs_root FROM workspaces WHERE id = '{workspace_id}'"
        )),
        Some(path_text(&fixture.roots.repository))
    );
    assert_eq!(fixture.sweeps_of(SESSION_ID), vec![false]);
}
