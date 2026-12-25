use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use notify::NullWatcher;
use rstest::rstest;
use rusqlite::params;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId, WorkspaceId};
use sidekicks_contracts::repo::workspace::WorkspaceBindRequest;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::writer::test_file::test_run_id;

use super::ExecutionRootSetupGate;
use crate::execution_root::test_fixture::{
    ExecutionRootFixture, MOUNT_ID, SESSION_ID, StandInMoves,
};
use crate::git::process::test_repository::{commit_empty, git_in, make_test_repository};
use crate::git::turn_snapshot::service::TurnSnapshotCaptureOutcome;
use crate::git::turn_snapshot::service::test_support::{service_reading, turn_of};
use crate::git::worktree::creation::rebuild::{PendingRebuild, RebuildClaim};
use crate::git::worktree::tree_records::ownership::{RegistrationRead, read_registration};
use crate::project::test_doubles::NoSessions;
use crate::run_setup_gates::{ParentRun, RunSetupContext, RunSetupGate, RunSetupGateError};
use crate::test_rows::{PARENT_ROWS_AT, project_and_mount_rows};

const OTHER_WORKSPACE_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4ea0";
// A second repository's mount, since a session holds one live workspace on each mount.
const OTHER_MOUNT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4ea2";
const OTHER_BRANCH_CONTEXT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4ea3";

// Far past any git call these tests make, so only a binding waiting on its own hold reaches it.
const DEADLOCK_BOUND: Duration = Duration::from_secs(60);

// When another of the session's runs bound itself after a helper's parent.
const SIBLING_BOUND_AT: &str = "2026-10-14T09:31:00.000Z";

/// The gate over the execution roots' fixture, whose mount records the repository's common folder
/// as its anchor.
struct GateFixture {
    roots: ExecutionRootFixture,
    moves: Arc<StandInMoves>,
    gate: ExecutionRootSetupGate<NullWatcher>,
}

impl GateFixture {
    async fn new() -> Self {
        let roots = ExecutionRootFixture::new().await;
        let moves = roots.stand_in_moves();
        let gate = roots.setup_gate(Arc::clone(&moves), Arc::new(NoSessions));
        Self { roots, moves, gate }
    }

    /// Binds the session to the repository in `execution_mode`, which lands `preparing`.
    async fn bind(&self, execution_mode: ExecutionMode) -> WorkspaceId {
        self.roots
            .workspaces
            .bind(&WorkspaceBindRequest {
                session_id: session_id(),
                repo_mount_id: RepoMountId::new(MOUNT_ID).expect("the id is a UUID"),
                execution_mode,
                directory: None,
            })
            .await
            .expect("the bind lands")
            .workspace_id
    }

    /// The gate's check of `context`, failing the test when it waits past the deadlock bound.
    async fn assert_ready(&self, context: &RunSetupContext) -> Result<(), RunSetupGateError> {
        tokio::time::timeout(DEADLOCK_BOUND, self.gate.assert_run_ready(context))
            .await
            .expect("the binding never waits on its own hold")
    }

    /// Mounts a second repository beside the first as [`OTHER_MOUNT_ID`], its anchor recorded,
    /// with two trees on new branches `trees`, and answers the repository and the trees.
    async fn mount_second_repository(&self, trees: [&str; 2]) -> (PathBuf, [PathBuf; 2]) {
        let scratch = self
            .roots
            .repository
            .parent()
            .expect("the repository sits in the scratch folder");
        let repository = make_test_repository(&self.roots.git, scratch, "second").await;
        for row in project_and_mount_rows(OTHER_MOUNT_ID, None) {
            self.roots
                .rows
                .execute_batch(&row)
                .expect("the second mount is stored");
        }
        self.roots
            .rows
            .execute(
                "UPDATE repo_mounts SET local_path = ?1, canonical_root = ?1, \
                 metadata = json_set(metadata, '$.commonDir', ?2) WHERE id = ?3",
                params![
                    repository.to_string_lossy(),
                    repository.join(".git").to_string_lossy(),
                    OTHER_MOUNT_ID
                ],
            )
            .expect("the second mount points at its repository");
        let mut folders = Vec::new();
        for branch in trees {
            let folder = scratch.join(branch);
            git_in(
                &self.roots.git,
                &repository,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    branch,
                    &folder.to_string_lossy(),
                ],
            )
            .await;
            folders.push(folder);
        }
        let folders = folders.try_into().expect("two trees are made");
        (repository, folders)
    }

    /// Stores a `ready` workspace of the session on `mount_id` bound at `root`, older than any the
    /// test binds, with its branch context.
    fn store_bound_workspace(&self, mount_id: &str, root: &Path) -> WorkspaceId {
        let root = root.to_string_lossy();
        self.roots
            .rows
            .execute_batch(&format!(
                "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, fs_root, \
                 state, metadata, created_at, updated_at) VALUES ('{OTHER_WORKSPACE_ID}', \
                 '{SESSION_ID}', '{mount_id}', 'boundRoot', '{root}', 'ready', \
                 json_object('boundRoot', '{root}', 'checkoutRoot', '{root}'), \
                 '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}');
                 INSERT INTO branch_contexts (id, workspace_id, base_branch, head_branch, \
                 created_at, updated_at) VALUES ('{OTHER_BRANCH_CONTEXT_ID}', \
                 '{OTHER_WORKSPACE_ID}', 'main', 'main', '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}')"
            ))
            .expect("the bound workspace is stored");
        WorkspaceId::new(OTHER_WORKSPACE_ID).expect("the id is a UUID")
    }

    // Writes a live context of a new run of the session at `root` of `repository` in
    // `workspace_id`, bound at `bound_at` with the stored workspace's branch context, and answers
    // the run.
    fn bind_parent_run(
        &self,
        workspace_id: WorkspaceId,
        repository: &Path,
        root: &Path,
        bound_at: &str,
    ) -> RunId {
        let run_id = test_run_id();
        self.roots
            .rows
            .execute(
                "INSERT INTO run_execution_contexts (run_id, session_id, workspace_id, \
                 execution_mode, execution_root, checkout_root, git_common_dir, \
                 branch_context_id, created_at) VALUES (?1, ?2, ?3, 'boundRoot', ?4, ?4, ?5, \
                 ?6, ?7)",
                params![
                    run_id.text().as_str(),
                    SESSION_ID,
                    workspace_id.text().as_str(),
                    root.to_string_lossy(),
                    repository.join(".git").to_string_lossy(),
                    OTHER_BRANCH_CONTEXT_ID,
                    bound_at
                ],
            )
            .expect("the parent's context is written");
        run_id
    }

    fn text(&self, sql: &str) -> Option<String> {
        self.roots
            .rows
            .query_row(sql, [], |row| row.get(0))
            .expect("the test reads a row")
    }

    fn contexts_of(&self, run_id: RunId) -> i64 {
        self.roots.count(&format!(
            "SELECT count(*) FROM run_execution_contexts WHERE run_id = '{run_id}'"
        ))
    }
}

/// Which of the run's two names carries its workspace.
#[derive(Clone, Copy, Debug)]
enum WorkspaceNaming {
    /// The provider started it beneath a parent run in that run's workspace.
    StartedIn,
    /// The person's send named it.
    Send,
}

#[tokio::test]
async fn a_run_whose_folder_holds_another_repository_is_refused_writing_no_context() {
    // Catches the common-folder compare dropped: the run would be bound in another repository's
    // checkout while the mount itself reads healthy.
    let fixture = GateFixture::new().await;
    let scratch = fixture
        .roots
        .repository
        .parent()
        .expect("the repository sits in the scratch folder")
        .to_path_buf();
    let other = make_test_repository(&fixture.roots.git, &scratch, "other").await;
    fixture.store_bound_workspace(MOUNT_ID, &other);
    let run_id = test_run_id();

    let refused = fixture
        .assert_ready(&run_context(run_id, None))
        .await
        .expect_err("the run's folder is another repository's");

    assert_eq!(
        unresolved_cause_code(refused).as_deref(),
        Some("repoMount.rootResolutionFailed")
    );
    assert_eq!(fixture.contexts_of(run_id), 0);
}

#[tokio::test]
async fn no_context_is_written_into_a_tree_whose_removal_commits_after_the_binding_read_it() {
    // Catches the retired-and-uncleaned clause dropped from the context write: the run would be
    // bound into a tree the sweep is about to delete.
    let fixture = GateFixture::new().await;
    fixture.bind(ExecutionMode::ProvisionedWorktree).await;
    fixture
        .assert_ready(&run_context(test_run_id(), None))
        .await
        .expect("the first run makes the tree");
    let run_id = test_run_id();
    let paused = fixture.gate.write_pause.arm();

    let context = run_context(run_id, None);
    let binding = fixture.assert_ready(&context);
    let retire = async {
        paused.reached.await.expect("the binding read its root");
        fixture
            .roots
            .rows
            .execute("UPDATE worktrees SET state = 'retired'", [])
            .expect("the tree's removal commits");
        paused
            .release
            .send(())
            .expect("the binding waits at its pause");
    };
    let (refused, ()) = tokio::join!(binding, retire);

    assert_eq!(
        unresolved_cause_code(refused.expect_err("the tree's removal refuses the run")).as_deref(),
        Some("workspace.rootUnavailable")
    );
    assert_eq!(fixture.contexts_of(run_id), 0);
}

#[rstest]
#[case::a_helper_started_in_its_parents_workspace(WorkspaceNaming::StartedIn)]
#[case::a_send_naming_it(WorkspaceNaming::Send)]
#[tokio::test]
async fn a_run_naming_an_older_workspace_is_placed_there_not_in_the_newest(
    #[case] naming: WorkspaceNaming,
) {
    // Catches the session's newest workspace taken for a run that names another: a helper would
    // leave its parent's process folder, and a send the workspace it named. A helper copying the
    // newest live context in its parent's workspace, not its own parent's, binds a sibling's root.
    let fixture = GateFixture::new().await;
    let newest = fixture.bind(ExecutionMode::BoundRoot).await;
    let (second, [parent_folder, sibling_folder]) = fixture
        .mount_second_repository(["parent-folder", "sibling-folder"])
        .await;
    let older = fixture.store_bound_workspace(OTHER_MOUNT_ID, &parent_folder);
    let run_id = test_run_id();
    let mut context = run_context(run_id, None);
    match naming {
        WorkspaceNaming::StartedIn => {
            let parent = fixture.bind_parent_run(older, &second, &parent_folder, PARENT_ROWS_AT);
            fixture.bind_parent_run(older, &second, &sibling_folder, SIBLING_BOUND_AT);
            context.parent_run = Some(ParentRun {
                workflow_run_id: None,
                run_id: parent,
                workspace_id: Some(older),
            });
        }
        WorkspaceNaming::Send => context.workspace_id = Some(older),
    }

    fixture
        .assert_ready(&context)
        .await
        .expect("the run is bound in the workspace it names");

    assert_eq!(
        fixture
            .text(&format!(
                "SELECT workspace_id || ' ' || execution_root FROM run_execution_contexts \
                 WHERE run_id = '{run_id}'"
            ))
            .as_deref(),
        Some(format!("{older} {}", parent_folder.to_string_lossy()).as_str())
    );
    assert_eq!(
        fixture.roots.workspace(newest).state,
        "preparing",
        "the newest workspace made nothing"
    );
}

#[rstest]
#[case::a_helper_started_in_it(WorkspaceNaming::StartedIn)]
#[case::a_send_naming_it(WorkspaceNaming::Send)]
#[tokio::test]
async fn a_run_naming_a_workspace_the_session_does_not_hold_is_refused_not_found(
    #[case] naming: WorkspaceNaming,
) {
    // Catches a named workspace that is absent passing as a session with no repository, or the
    // helper's started-in workspace left out of the refusal, which would run it unplaced.
    let fixture = GateFixture::new().await;
    fixture.bind(ExecutionMode::BoundRoot).await;
    let run_id = test_run_id();
    let absent = WorkspaceId::new(OTHER_WORKSPACE_ID).expect("the id is a UUID");
    let mut context = run_context(run_id, None);
    match naming {
        WorkspaceNaming::StartedIn => {
            context.parent_run = Some(ParentRun {
                workflow_run_id: None,
                run_id: test_run_id(),
                workspace_id: Some(absent),
            });
        }
        WorkspaceNaming::Send => context.workspace_id = Some(absent),
    }

    let refused = fixture
        .assert_ready(&context)
        .await
        .expect_err("the named workspace is not the session's");

    assert_eq!(
        unresolved_cause_code(refused).as_deref(),
        Some("workspace.notFound")
    );
    assert_eq!(fixture.moves.sweeps.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.contexts_of(run_id), 0);
}

#[tokio::test]
async fn a_helper_binds_at_its_parents_root_leaving_the_held_move_for_the_parents_end() {
    // Catches a helper's start taken as a run boundary: the held move would be applied mid-run
    // and the helper bound in the folder it moved to, or taken and dropped; a sweep would run.
    let fixture = GateFixture::new().await;
    let workspace_id = fixture.bind(ExecutionMode::BoundRoot).await;
    let parent = test_run_id();
    fixture
        .assert_ready(&run_context(parent, None))
        .await
        .expect("the parent is bound");
    let sweeps_at_parent = fixture.moves.sweeps.load(Ordering::SeqCst);
    let person_tree = fixture.roots.add_tree("person-made").await;
    *lock(&fixture.moves.pending) = Some(person_tree.clone());
    let helper = test_run_id();
    let mut context = run_context(helper, None);
    context.parent_run = Some(ParentRun {
        workflow_run_id: None,
        run_id: parent,
        workspace_id: Some(workspace_id),
    });

    fixture
        .assert_ready(&context)
        .await
        .expect("the helper is bound beside its parent");

    let root_of = |run_id: RunId| {
        fixture.text(&format!(
            "SELECT execution_root FROM run_execution_contexts WHERE run_id = '{run_id}'"
        ))
    };
    assert_eq!(
        root_of(helper),
        root_of(parent),
        "the helper works at its parent's root"
    );
    assert_ne!(
        root_of(helper).as_deref(),
        Some(person_tree.to_string_lossy().as_ref())
    );
    assert_eq!(
        *lock(&fixture.moves.pending),
        Some(person_tree),
        "the held move waits for the parent's end"
    );
    assert_eq!(
        fixture.moves.sweeps.load(Ordering::SeqCst),
        sweeps_at_parent
    );
}

#[tokio::test]
async fn a_preparing_workspace_with_a_pending_move_binds_under_the_gates_one_hold() {
    // Catches a held call that takes the preparation lock again: the pending move's held form or
    // the run's prepare would wait on the gate's own hold, past the bound.
    let fixture = GateFixture::new().await;
    let workspace_id = fixture.bind(ExecutionMode::BoundRoot).await;
    let person_tree = fixture.roots.add_tree("person-made").await;
    *lock(&fixture.moves.pending) = Some(person_tree.clone());
    let run_id = test_run_id();

    fixture
        .assert_ready(&run_context(run_id, None))
        .await
        .expect("the pending move and the binding land under one hold");

    assert_eq!(fixture.roots.workspace(workspace_id).state, "ready");
    assert_eq!(
        fixture
            .text(&format!(
                "SELECT execution_root FROM run_execution_contexts WHERE run_id = '{run_id}'"
            ))
            .as_deref(),
        Some(person_tree.to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn a_deleted_tree_comes_back_on_its_branch_and_a_folder_standing_there_is_never_written() {
    // Catches the rebuild dropped, which refuses the run on a tree deleted outside the app, its
    // put-back of the newest capture dropped, which loses the session's uncommitted work, and
    // `rebuild_or_refuse_held`'s gone-folder check dropped, which would make a tree in a folder
    // that stands at the root, its check for the tree a stopped rebuild left at the folder
    // dropped, which refuses every later run until the person deletes that folder, the settling of
    // the preparation that stop left open dropped, which makes the session a new tree, and the
    // finish of a rebuild a stop cut short after its checkout dropped, which loses the session's
    // uncommitted work, and the finish's paths left as they stand dropped, which writes over what
    // the person changed in the tree since its checkout.
    let fixture = GateFixture::new().await;
    let workspace_id = fixture.bind(ExecutionMode::ProvisionedWorktree).await;
    let first_run = test_run_id();
    fixture
        .assert_ready(&run_context(first_run, None))
        .await
        .expect("the first run makes the tree");
    let tree = PathBuf::from(
        fixture
            .text("SELECT fs_root FROM worktrees")
            .expect("a tree"),
    );
    let branch = fixture
        .text("SELECT branch_name FROM worktrees")
        .expect("the tree's branch");
    std::fs::write(tree.join("tracked.txt"), "committed").expect("the file is written");
    git_in(&fixture.roots.git, &tree, &["add", "tracked.txt"]).await;
    commit_empty(&fixture.roots.git, &tree, "tracked").await;
    std::fs::write(tree.join("tracked.txt"), "changed").expect("the file is changed");
    std::fs::write(tree.join("notes.txt"), "uncommitted").expect("the file is written");
    std::fs::write(tree.join("plan.txt"), "planned").expect("the file is written");
    let owner = session_storage_folder(&fixture.roots.data_folder, &session_id());
    let snapshots = service_reading(
        fixture.roots.git.clone(),
        &fixture.roots.database,
        Arc::new(KeyedLock::new()),
        Arc::clone(&fixture.roots.packing),
    );
    let mut turn = turn_of(&tree, &owner, first_run, 1);
    // Named for the lineage of the mount the tree's workspace is on, as a run's capture is.
    turn.checkout.lineage_id = RepoMountId::new(MOUNT_ID).expect("the id is a UUID");
    let captured = snapshots.capture_turn_snapshot(None, &turn).await;
    assert!(
        matches!(captured, TurnSnapshotCaptureOutcome::Captured { .. }),
        "the turn's end captures the tree: {captured:?}"
    );
    std::fs::remove_dir_all(&tree).expect("the tree's folder is deleted outside the app");
    let notices = || {
        fixture.roots.count(
            "SELECT count(*) FROM session_events WHERE type = 'session.notice.posted' \
             AND json_extract(payload, '$.kind') = 'worktreeRebuilt'",
        )
    };

    let second_run = test_run_id();
    fixture
        .assert_ready(&run_context(second_run, None))
        .await
        .expect("the tree is rebuilt and the run bound in it");

    assert_eq!(
        git_in(
            &fixture.roots.git,
            &tree,
            &["symbolic-ref", "--short", "HEAD"]
        )
        .await,
        branch
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("tracked.txt")).expect("the file reads"),
        "changed"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("notes.txt")).expect("the file reads"),
        "uncommitted"
    );
    assert_eq!(
        git_in(&fixture.roots.git, &tree, &["status", "--porcelain"]).await,
        "M tracked.txt\n?? notes.txt\n?? plan.txt",
        "the work comes back uncommitted, the tree's index at its branch"
    );
    assert_eq!(notices(), 1);
    assert_eq!(
        fixture
            .text(&format!(
                "SELECT execution_root FROM run_execution_contexts WHERE run_id = '{second_run}'"
            ))
            .as_deref(),
        Some(tree.to_string_lossy().as_ref())
    );

    // A rebuild stopped after moving its tree into the folder, before the checkout finished, left
    // it there on a branch of its own spelling that no ref holds, beside a file the cut checkout
    // wrote, and its workspace `preparing` with no root, its checkout still the tree's folder.
    let repository = &fixture.roots.repository;
    let tree_text = tree.to_string_lossy().into_owned();
    git_in(
        &fixture.roots.git,
        repository,
        &["worktree", "remove", "--force", "--force", &tree_text],
    )
    .await;
    git_in(
        &fixture.roots.git,
        repository,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            &tree_text,
            &branch,
        ],
    )
    .await;
    git_in(
        &fixture.roots.git,
        &tree,
        &[
            "symbolic-ref",
            "HEAD",
            "refs/heads/sidekicks-rebuilding-0123456789abcdef0123456789abcdef",
        ],
    )
    .await;
    let interrupted = PendingRebuild {
        beside: tree.with_file_name("tree.rebuilding-0123456789abcdef0123456789abcdef"),
        claim: RebuildClaim::Registered {
            head: git_in(&fixture.roots.git, repository, &["rev-parse", &branch]).await,
            registration: read_registration(
                &fixture.roots.git,
                None,
                &tree,
                RegistrationRead::Register,
            )
            .await
            .expect("the moved checkout reads")
            .expect("the moved checkout is registered"),
            reason: "0123456789abcdef0123456789abcdef".into(),
        },
    };
    fixture
        .roots
        .rows
        .execute(
            "UPDATE worktrees SET pending_rebuild = ?",
            [interrupted.text()],
        )
        .expect("the rebuild was recorded before checkout");
    std::fs::write(tree.join("tracked.txt"), "half").expect("the cut checkout's file is written");
    fixture
        .roots
        .rows
        .execute(
            "UPDATE workspaces SET state = 'preparing', fs_root = NULL WHERE id = ?1",
            [workspace_id.text().as_str()],
        )
        .expect("the stop leaves the bracket open");
    assert_eq!(
        fixture
            .text("SELECT json_extract(metadata, '$.checkoutRoot') FROM workspaces")
            .as_deref(),
        Some(tree_text.as_str())
    );

    let third_run = test_run_id();
    fixture
        .assert_ready(&run_context(third_run, None))
        .await
        .expect("the cut rebuild's tree is removed and the tree rebuilt");

    assert_eq!(
        git_in(
            &fixture.roots.git,
            &tree,
            &["symbolic-ref", "--short", "HEAD"]
        )
        .await,
        branch
    );
    assert_eq!(
        git_in(&fixture.roots.git, &tree, &["status", "--porcelain"]).await,
        "M tracked.txt\n?? notes.txt\n?? plan.txt",
        "the cut checkout's file is gone and the captured work is back"
    );
    assert_eq!(notices(), 2);
    assert_eq!(fixture.roots.count("SELECT count(*) FROM worktrees"), 1);
    assert_eq!(
        fixture
            .text(&format!(
                "SELECT execution_root FROM run_execution_contexts WHERE run_id = '{third_run}'"
            ))
            .as_deref(),
        Some(tree_text.as_str())
    );

    // A rebuild stopped after its checkout, before its work went back: the tree stands on its
    // branch under the rebuild's own record name, which its row was never stamped with.
    git_in(
        &fixture.roots.git,
        repository,
        &["worktree", "remove", "--force", "--force", &tree_text],
    )
    .await;
    let record_name = format!(
        "{}.rebuilding-fedcba9876543210fedcba9876543210",
        tree.file_name()
            .expect("the tree's folder has a name")
            .to_string_lossy()
    );
    let beside = tree.with_file_name(&record_name);
    let beside_text = beside.to_string_lossy().into_owned();
    git_in(
        &fixture.roots.git,
        repository,
        &[
            "worktree",
            "add",
            "--detach",
            "--no-checkout",
            &beside_text,
            &branch,
        ],
    )
    .await;
    git_in(
        &fixture.roots.git,
        repository,
        &["worktree", "move", &beside_text, &tree_text],
    )
    .await;
    git_in(
        &fixture.roots.git,
        &tree,
        &["checkout", "--no-guess", &branch, "--"],
    )
    .await;
    let interrupted = PendingRebuild {
        beside,
        claim: RebuildClaim::Registered {
            head: git_in(&fixture.roots.git, repository, &["rev-parse", &branch]).await,
            registration: read_registration(
                &fixture.roots.git,
                None,
                &tree,
                RegistrationRead::Register,
            )
            .await
            .expect("the checked-out tree reads")
            .expect("the checked-out tree is registered"),
            reason: "fedcba9876543210fedcba9876543210".into(),
        },
    };
    fixture
        .roots
        .rows
        .execute(
            "UPDATE worktrees SET pending_rebuild = ?",
            [interrupted.text()],
        )
        .expect("the rebuild remains registered until work is restored");
    // The person changed the tree since: a file the capture changed, and one where it adds a file.
    std::fs::write(tree.join("tracked.txt"), "the person's edit").expect("the file is changed");
    std::fs::write(tree.join("notes.txt"), "the person's notes").expect("the file is written");
    fixture
        .roots
        .workspaces
        .mark_root_lost(workspace_id, "the rebuild stopped")
        .await
        .expect("the workspace is parked");

    fixture
        .assert_ready(&run_context(test_run_id(), None))
        .await
        .expect("the cut rebuild is finished and the run bound in it");

    assert_eq!(
        git_in(&fixture.roots.git, &tree, &["status", "--porcelain"]).await,
        "M tracked.txt\n?? notes.txt\n?? plan.txt",
        "the stopped rebuild's work is put back"
    );
    for (file, content) in [
        ("tracked.txt", "the person's edit"),
        ("notes.txt", "the person's notes"),
        ("plan.txt", "planned"),
    ] {
        assert_eq!(
            std::fs::read_to_string(tree.join(file)).expect("the file reads"),
            content,
            "the person's files stand and the capture's other work is written"
        );
    }
    assert_eq!(notices(), 3);
    assert_eq!(
        fixture
            .text("SELECT json_extract(git_registration, '$.git_id') FROM worktrees")
            .as_deref(),
        Some(record_name.as_str())
    );

    std::fs::remove_dir_all(&tree).expect("the tree's folder is deleted again");
    fixture
        .roots
        .workspaces
        .mark_root_lost(workspace_id, "the folder is gone")
        .await
        .expect("the workspace is parked");
    std::fs::create_dir(&tree).expect("a folder of the person's stands at the root");
    std::fs::write(tree.join("mine.txt"), "the person's").expect("the file is written");

    let refused = fixture
        .assert_ready(&run_context(test_run_id(), None))
        .await
        .expect_err("a folder stands where the tree was");

    assert_eq!(
        unresolved_cause_code(refused).as_deref(),
        Some("workspace.rootUnavailable")
    );
    let entries: Vec<String> = std::fs::read_dir(&tree)
        .expect("the folder lists")
        .map(|entry| {
            let name = entry.expect("the entry reads").file_name();
            name.to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(entries, ["mine.txt"]);
    assert_eq!(
        std::fs::read_to_string(tree.join("mine.txt")).expect("the file reads"),
        "the person's"
    );
    assert_eq!(notices(), 3);
}

#[tokio::test]
async fn a_first_creation_a_stop_cut_short_is_adopted_not_made_again() {
    // Catches the tree a preparation is making left unnamed on its workspace, or not read back by
    // the settling of a cut preparation: a stop after the creator made the tree, before the
    // bracket completed, leaves the workspace `preparing` at the project's own checkout, and the
    // next run makes a second tree beside the first. Catches too the carry's stash that stop left
    // in the person's repository kept after the tree holding its work is adopted, or another
    // stash dropped in its place.
    let fixture = GateFixture::new().await;
    fixture.bind(ExecutionMode::ProvisionedWorktree).await;
    fixture
        .assert_ready(&run_context(test_run_id(), None))
        .await
        .expect("the first run makes the tree");
    let tree = fixture
        .text("SELECT fs_root FROM worktrees")
        .expect("a tree");
    let recorded =
        fixture.text("SELECT json_extract(metadata, '$.preparingWorktreeId') FROM workspaces");
    assert_eq!(
        recorded, None,
        "the completed preparation clears the tree it made"
    );
    fixture
        .roots
        .rows
        .execute(
            "UPDATE workspaces SET state = 'preparing', fs_root = NULL, \
             metadata = json_set(metadata, '$.checkoutRoot', ?1, \
             '$.preparingWorktreeId', (SELECT id FROM worktrees))",
            [fixture.roots.repository.to_string_lossy()],
        )
        .expect("the workspace is left as a stop after the tree's creation leaves it");
    let worktree_id = fixture
        .text("SELECT id FROM worktrees")
        .expect("the tree's id");
    let owner = read_registration(
        &fixture.roots.git,
        None,
        Path::new(&tree),
        RegistrationRead::Check,
    )
    .await
    .expect("the tree reads")
    .expect("the tree has a registration");
    let id = sidekicks_contracts::worktree::lifecycle::WorktreeId::new(&worktree_id)
        .expect("the worktree id reads");
    let repository = &fixture.roots.repository;
    for (file, message) in [
        (
            "carried.txt",
            crate::git::worktree::carry::carry_stash_message(&id, &owner),
        ),
        ("mine.txt", "the person's own".to_owned()),
    ] {
        std::fs::write(repository.join(file), "work\n").expect("the work is written");
        git_in(
            &fixture.roots.git,
            repository,
            &[
                "stash",
                "push",
                "--quiet",
                "--include-untracked",
                "--message",
                &message,
            ],
        )
        .await;
    }

    let second_run = test_run_id();
    fixture
        .assert_ready(&run_context(second_run, None))
        .await
        .expect("the run binds in the tree the cut preparation made");

    assert_eq!(fixture.roots.count("SELECT count(*) FROM worktrees"), 1);
    assert_eq!(
        fixture.text(&format!(
            "SELECT execution_root FROM run_execution_contexts WHERE run_id = '{second_run}'"
        )),
        Some(tree)
    );
    assert_eq!(
        git_in(
            &fixture.roots.git,
            repository,
            &["stash", "list", "--format=%gs"]
        )
        .await,
        "On main: the person's own"
    );
}

fn session_id() -> SessionId {
    SessionId::new(SESSION_ID).expect("the id is a UUID")
}

fn run_context(run_id: RunId, workspace_id: Option<WorkspaceId>) -> RunSetupContext {
    RunSetupContext {
        run_id,
        session_id: session_id(),
        opening_words: None,
        workspace_id,
        parent_run: None,
        execution_posture: serde_json::from_value(json!({
            "mode": "yolo",
            "credentialPolicyRef": "curated-credentials",
            "writableRoots": [],
        }))
        .expect("the posture reads"),
    }
}

// The unresolved refusal the gate answers, checked for its code, and its cause's code.
fn unresolved_cause_code(error: RunSetupGateError) -> Option<String> {
    let RunSetupGateError::Refused(DomainError { code, detail, .. }) = error else {
        panic!("the run is refused, not failed: {error}");
    };
    assert_eq!(code, RefusalCode::WorkspaceExecutionRootUnresolved);
    detail
        .and_then(|detail| detail.get("causeCode").cloned())
        .and_then(|cause_code| cause_code.as_str().map(str::to_owned))
}
