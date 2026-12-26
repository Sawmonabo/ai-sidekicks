use std::path::Path;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use notify::NullWatcher;
use rusqlite::params;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::folders::{
    RepoMountMoveRequest, RepoMountReattachConflictDetails, RepoMountReattachResponse,
    RepoMountRequest,
};
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId};
use sidekicks_contracts::session::directory::SessionWorkingFolderMissingDetails;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::worktree::lifecycle::RunningHolder;
use sidekicks_ipc::domain_error::{DomainError, refusal_fields};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use tokio_util::sync::CancellationToken;

use super::{
    RepoMountReattachError, RepoMountReattachService, RepoMountReattachServiceDeps,
    RunningHolderLookup, RunningHolderLookupError,
};
use crate::event_emitter::WorkspaceEventEmitter;
use crate::execution_root::test_fixture::{ExecutionRootFixture, MOUNT_ID, SESSION_ID};
use crate::git::process::test_git_runner;
use crate::git::process::test_repository::{commit_empty, git_in, make_test_repository};
use crate::git::turn_snapshot::capture::GitFloorReports;
use crate::git::turn_snapshot::repack::CapturePacking;
use crate::git::worktree::event_emitter::WorktreeEventEmitter;
use crate::git::worktree::tree_records::ownership::{RegistrationRead, read_registration};
use crate::lost_folder::LostFolderCheck;
use crate::repo::root_resolver::RepoRootResolver;
use crate::test_rows::PARENT_ROWS_AT;

const LISTED_TREE_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e91";
const UNLISTED_TREE_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e92";
const RUNNING_AGENT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e93";
const SECOND_SESSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e95";
const LEAD_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e90";
const RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e94";

/// Answers every run as an agent's run for [`RUNNING_AGENT_ID`].
struct FixedRunAgent;

impl RunningHolderLookup for FixedRunAgent {
    fn read_running_holder<'a>(
        &'a self,
        _session_id: &'a SessionId,
        run_id: &'a str,
    ) -> BoxFuture<'a, Result<RunningHolder, RunningHolderLookupError>> {
        async move {
            assert_eq!(run_id, RUN_ID, "the latest live agent holds the project");
            Ok(running_holder())
        }
        .boxed()
    }
}

/// The re-attach over the execution roots' fixture, whose mount records the repository's common
/// folder as its anchor.
struct ReattachFixture {
    roots: ExecutionRootFixture,
    packing: Arc<CapturePacking>,
    service: Arc<RepoMountReattachService<NullWatcher>>,
}

impl ReattachFixture {
    async fn new() -> Self {
        Self::with_health_events(|roots| {
            Arc::new(WorkspaceEventEmitter::new(Arc::clone(&roots.log.service)))
        })
        .await
    }

    /// The fixture whose health pass sends each verdict through what `health_events` makes.
    async fn with_health_events(
        health_events: impl FnOnce(&ExecutionRootFixture) -> Arc<WorkspaceEventEmitter>,
    ) -> Self {
        let roots = ExecutionRootFixture::new().await;
        roots
            .rows
            .execute(
                "UPDATE repo_mounts SET metadata = json_set(metadata, '$.commonDir', ?1) \
                 WHERE id = ?2",
                params![roots.repository.join(".git").to_string_lossy(), MOUNT_ID],
            )
            .expect("the mount records its anchor");
        let packing = Arc::new(CapturePacking::new(
            test_git_runner(),
            Arc::new(GitFloorReports::default()),
        ));
        let service = Arc::new(RepoMountReattachService::new(
            RepoMountReattachServiceDeps {
                writer: Arc::clone(&roots.log.writer),
                reads: Arc::clone(&roots.reads),
                workspaces: Arc::clone(&roots.workspaces),
                execution_roots: Arc::clone(&roots.service),
                events: Arc::new(WorkspaceEventEmitter::new(Arc::clone(&roots.log.service))),
                worktree_events: Arc::new(WorktreeEventEmitter::new(Arc::clone(
                    &roots.log.service,
                ))),
                resolver: RepoRootResolver::new(test_git_runner()),
                holders: Arc::new(FixedRunAgent),
                packing: Arc::clone(&packing),
                data_folder: roots.scratch.path().join("data"),
                checkpoints: None,
                attach_notice: Arc::default(),
                health: roots.mount_health(health_events(&roots)),
            },
        ));
        Self {
            roots,
            packing,
            service,
        }
    }

    async fn reattach(
        &self,
        repo_mount_id: &str,
    ) -> Result<RepoMountReattachResponse, RepoMountReattachError> {
        self.service
            .reattach(
                &RepoMountRequest {
                    repo_mount_id: RepoMountId::new(repo_mount_id).expect("the id is a UUID"),
                },
                &CancellationToken::new(),
            )
            .await
    }

    async fn move_to(
        &self,
        repo_mount_id: &str,
        folder: &Path,
    ) -> Result<RepoMountReattachResponse, RepoMountReattachError> {
        self.service
            .move_to_folder(
                &RepoMountMoveRequest {
                    repo_mount_id: RepoMountId::new(repo_mount_id).expect("the id is a UUID"),
                    local_path: FilesystemPath::new(folder.to_string_lossy().into_owned())
                        .expect("the path is short"),
                    place: None,
                },
                &CancellationToken::new(),
            )
            .await
    }

    fn text(&self, sql: &str) -> Option<String> {
        self.roots
            .rows
            .query_row(sql, [], |row| row.get(0))
            .expect("the test reads a row")
    }

    /// Every mount row, every workspace's mount and the event count, which a refusal leaves as
    /// they were.
    fn written(&self) -> (i64, Option<String>, i64) {
        (
            self.roots
                .count("SELECT count(*) FROM repo_mounts WHERE state = 'attached'"),
            self.text("SELECT group_concat(repo_mount_id) FROM workspaces"),
            self.roots.count("SELECT count(*) FROM session_events"),
        )
    }
}

#[tokio::test]
async fn a_reattach_moves_the_workspaces_and_listed_trees_and_retires_the_rest() {
    // Catches the listed trees' move dropped: the listed tree would stay on the old mount and be
    // retired with the unlisted one; and by the replaced mount left off the new mount's health: a
    // session's banner for the old mount would have no fact to end on.
    let fixture = ReattachFixture::new().await;
    let workspace_id = fixture.roots.bind().await;
    fixture
        .roots
        .prepare(workspace_id, None)
        .await
        .expect("the workspace roots at the repository");
    let git = &fixture.roots.git;
    let unlisted = fixture.roots.add_tree("old-tree").await;
    let old_owner = read_registration(git, None, &unlisted, RegistrationRead::Register)
        .await
        .expect("the old checkout can be read")
        .expect("the old checkout is linked");
    let common_folder = fixture.roots.replace_repository().await;
    let listed = fixture.roots.add_tree("new-tree").await;
    let owner = read_registration(git, None, &listed, RegistrationRead::Register)
        .await
        .expect("the new checkout can be read")
        .expect("the new checkout is linked");
    for (id, branch, folder, registration) in [
        (LISTED_TREE_ID, "new-tree", &listed, owner),
        (UNLISTED_TREE_ID, "old-tree", &unlisted, old_owner),
    ] {
        fixture
            .roots
            .rows
            .execute(
                "INSERT INTO worktrees (id, repo_mount_id, created_by_session_id, branch_name, \
                 base_ref, fs_root, state, created_at, updated_at, git_registration) \
                 VALUES (?1, ?2, ?3, ?4, 'main', ?5, 'ready', ?6, ?6, ?7)",
                params![
                    id,
                    MOUNT_ID,
                    SESSION_ID,
                    branch,
                    folder.to_string_lossy(),
                    PARENT_ROWS_AT,
                    registration.text()
                ],
            )
            .expect("the daemon's tree is recorded");
    }

    let response = fixture
        .reattach(MOUNT_ID)
        .await
        .expect("the mount is re-attached");

    let new_mount = response.repo_mount_id.text().as_str().to_owned();
    assert_ne!(new_mount, MOUNT_ID);
    assert_eq!(
        fixture.text(&format!(
            "SELECT state FROM repo_mounts WHERE id = '{MOUNT_ID}'"
        )),
        Some("detached".to_owned())
    );
    assert_eq!(
        fixture.text(&format!(
            "SELECT json_extract(metadata, '$.commonDir') FROM repo_mounts \
             WHERE id = '{new_mount}' AND state = 'attached' AND project_id = '{MOUNT_ID}'"
        )),
        Some(common_folder.to_string_lossy().into_owned())
    );
    assert_eq!(
        fixture.text(&format!(
            "SELECT repo_mount_id || ' ' || state FROM workspaces WHERE id = '{workspace_id}'"
        )),
        Some(format!("{new_mount} ready"))
    );
    assert_eq!(
        fixture.text(&format!(
            "SELECT repo_mount_id || ' ' || state FROM worktrees WHERE id = '{LISTED_TREE_ID}'"
        )),
        Some(format!("{new_mount} ready"))
    );
    assert_eq!(
        fixture.text(&format!(
            "SELECT repo_mount_id || ' ' || state || ' ' || (cleaned_at IS NOT NULL) \
             FROM worktrees WHERE id = '{UNLISTED_TREE_ID}'"
        )),
        Some(format!("{MOUNT_ID} retired 1"))
    );
    assert!(unlisted.exists(), "a retired tree's folder stays on disk");
    assert_eq!(
        fixture.roots.count(&format!(
            "SELECT count(*) FROM session_events WHERE type = 'worktree.retired' \
             AND json_extract(payload, '$.worktreeId') = '{UNLISTED_TREE_ID}'"
        )),
        1
    );
    // The session's stream names the mount the re-attach replaced, once, on the new mount's health.
    assert_eq!(
        fixture.text(&format!(
            "SELECT group_concat(type || ' ' || json_extract(payload, '$.repoMountId')) \
             FROM session_events WHERE session_id = '{SESSION_ID}' \
             AND json_extract(payload, '$.replacedRepoMountId') = '{MOUNT_ID}'"
        )),
        Some(format!("repoMount.health.changed {new_mount}"))
    );
}

#[tokio::test]
async fn a_run_that_starts_after_the_checks_refuses_the_write_naming_its_agent() {
    // Catches the running check's expected count of zero dropped from the write: the re-attach
    // would commit under the run that started after its read.
    let fixture = ReattachFixture::new().await;
    let workspace_id: WorkspaceId = fixture.roots.bind().await;
    fixture.roots.replace_repository().await;
    let before = fixture.written();
    let paused = fixture.service.write_pause.arm();
    let reattach = tokio::spawn({
        let service = Arc::clone(&fixture.service);
        async move {
            service
                .reattach(
                    &RepoMountRequest {
                        repo_mount_id: RepoMountId::new(MOUNT_ID).expect("the id is a UUID"),
                    },
                    &CancellationToken::new(),
                )
                .await
        }
    });
    paused
        .reached
        .await
        .expect("the re-attach passed its checks");

    fixture
        .roots
        .rows
        .execute_batch(&format!(
            "INSERT INTO branch_contexts (id, workspace_id, base_branch, head_branch, created_at, \
             updated_at) VALUES ('branch-context', '{workspace_id}', 'main', 'main', \
             '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}');
             INSERT INTO run_execution_contexts (run_id, session_id, workspace_id, \
             execution_mode, execution_root, checkout_root, git_common_dir, branch_context_id, \
             created_at, checkout_identity) VALUES \
             ('{LEAD_RUN_ID}', '{SESSION_ID}', '{workspace_id}', 'boundRoot', \
             '/repos/app', '/repos/app', '/repos/app/.git', 'branch-context', \
             '{PARENT_ROWS_AT}', json_object()), \
             ('{RUN_ID}', '{SESSION_ID}', '{workspace_id}', 'boundRoot', \
             '/repos/app', '/repos/app', '/repos/app/.git', 'branch-context', \
             '{PARENT_ROWS_AT}', json_object())"
        ))
        .expect("the run starts");
    paused
        .release
        .send(())
        .expect("the re-attach waits at its pause");
    let refused = refusal(
        reattach
            .await
            .expect("the re-attach's task ends")
            .expect_err("the run holds the project"),
    );

    assert_eq!(refused.code, RefusalCode::RepoMountReattachConflict);
    assert_eq!(
        refused.detail,
        Some(Box::new(refusal_fields(RepoMountReattachConflictDetails {
            running_session_id: SessionId::new(SESSION_ID).expect("the id is a UUID"),
            running_holder: running_holder(),
        })))
    );
    assert_eq!(fixture.written(), before);
}

#[tokio::test]
async fn a_lost_mount_follows_its_repository_keeping_every_id_and_refuses_another() {
    // Catches the repository check dropped or keyed on the folder: another repository's folder
    // would take the project; and the checkout's paths or the trees' links left at the old root:
    // the workspace or the tree would turn `rootLost` or retired.
    let fixture = ReattachFixture::new().await;
    let git = &fixture.roots.git;
    let workspace_id = fixture.roots.bind().await;
    fixture
        .roots
        .prepare(workspace_id, None)
        .await
        .expect("the workspace roots at the repository");
    let tree = fixture.roots.add_tree("session-tree").await;
    let owner = read_registration(git, None, &tree, RegistrationRead::Register)
        .await
        .expect("the checkout can be read")
        .expect("the checkout is linked");
    fixture
        .roots
        .rows
        .execute(
            "INSERT INTO worktrees (id, repo_mount_id, created_by_session_id, branch_name, \
             base_ref, fs_root, state, created_at, updated_at, git_registration) \
             VALUES (?1, ?2, ?3, 'session-tree', 'main', ?4, 'ready', ?5, ?5, ?6)",
            params![
                LISTED_TREE_ID,
                MOUNT_ID,
                SESSION_ID,
                tree.to_string_lossy(),
                PARENT_ROWS_AT,
                owner.text()
            ],
        )
        .expect("the daemon's tree is recorded");
    let repository = fixture.roots.repository.clone();
    let root_commit = git_in(git, &repository, &["rev-list", "--max-parents=0", "HEAD"]).await;
    fixture
        .roots
        .rows
        .execute(
            "UPDATE repo_mounts SET metadata = json_set(metadata, '$.rootCommit', ?1) \
             WHERE id = ?2",
            params![root_commit, MOUNT_ID],
        )
        .expect("the mount records its first commit");
    let scratch = repository
        .parent()
        .expect("the repository sits in the scratch folder")
        .to_path_buf();
    // Its own first commit, so it shares no history with the mount's repository.
    git_in(git, &scratch, &["init", "--quiet", "other"]).await;
    let other = scratch.join("other");
    for setting in [
        ["user.name", "Test"],
        ["user.email", "test@example.invalid"],
    ] {
        git_in(git, &other, &["config", setting[0], setting[1]]).await;
    }
    commit_empty(git, &other, "another project").await;

    // Moved away, another repository in its place: `identityMismatch`.
    let moved = scratch.join("moved");
    std::fs::rename(&repository, &moved).expect("the repository moves");
    make_test_repository(git, &scratch, "app").await;
    git_in(
        git,
        &repository,
        &[
            "init",
            "--quiet",
            "--separate-git-dir",
            &scratch.join("impostor.git").to_string_lossy(),
        ],
    )
    .await;
    let before = fixture.written();
    let refused = refusal(
        fixture
            .move_to(MOUNT_ID, &other)
            .await
            .expect_err("another repository is not the mount's"),
    );
    assert_eq!(refused.code, RefusalCode::RepoMountRepositoryDiffers);
    assert_eq!(fixture.written(), before);

    let mut mount = MOUNT_ID.to_owned();
    // Then moved again with nothing left behind: `unreachable`.
    for (from, to) in [
        (None, moved.clone()),
        (Some(moved), scratch.join("moved-again")),
    ] {
        if let Some(from) = from {
            std::fs::rename(&from, &to).expect("the repository moves again");
        }
        let response = fixture
            .move_to(&mount, &to)
            .await
            .expect("the mount follows its repository");
        let new_mount = response.repo_mount_id.text().as_str().to_owned();
        let to = to.to_string_lossy();
        assert_eq!(
            fixture.text(&format!(
                "SELECT canonical_root || ' ' || project_id FROM repo_mounts \
                 WHERE id = '{new_mount}' AND state = 'attached'"
            )),
            Some(format!("{to} {MOUNT_ID}"))
        );
        assert_eq!(
            fixture.text(&format!(
                "SELECT folder_path FROM projects WHERE id = '{MOUNT_ID}'"
            )),
            Some(to.clone().into_owned())
        );
        assert_eq!(
            fixture.text(&format!(
                "SELECT repo_mount_id || ' ' || state || ' ' || fs_root FROM workspaces \
                 WHERE id = '{workspace_id}'"
            )),
            Some(format!("{new_mount} ready {to}"))
        );
        assert_eq!(
            fixture.text(&format!(
                "SELECT repo_mount_id || ' ' || state FROM worktrees WHERE id = '{LISTED_TREE_ID}'"
            )),
            Some(format!("{new_mount} ready"))
        );
        assert_eq!(
            fixture.roots.count(&format!(
                "SELECT count(*) FROM session_events WHERE type = 'repoMount.health.changed' \
                 AND json_extract(payload, '$.repoMountId') = '{new_mount}' \
                 AND json_extract(payload, '$.health.status') = 'healthy'"
            )),
            1
        );
        mount = new_mount;
    }

    insert_session_row(&fixture.roots.rows, SECOND_SESSION_ID, None, None);
    fixture
        .roots
        .rows
        .execute(
            "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, state, fs_root,
                                 created_at, updated_at, metadata)
         VALUES (?1, ?2, ?3, 'provisionedWorktree', 'ready', ?4, ?5, ?5,
                 json_object('checkoutRoot', ?4, 'checkoutWorktreeId', ?6))",
            params![
                "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e98",
                SECOND_SESSION_ID,
                mount,
                tree.to_string_lossy(),
                PARENT_ROWS_AT,
                LISTED_TREE_ID
            ],
        )
        .expect("a second session works in the tree");
    std::fs::rename(scratch.join("moved-again"), scratch.join("gone"))
        .expect("the repository moves out of reach");
    fixture
        .roots
        .rows
        .execute(
            "UPDATE repo_mounts SET metadata = json_remove(metadata, '$.rootCommit') WHERE id = ?1",
            params![mount],
        )
        .expect("the service never read this mount's first commit");
    let response = fixture
        .move_to(&mount, &other)
        .await
        .expect("without a first commit the chosen repository takes the project");
    assert_eq!(
        fixture.text(&format!(
            "SELECT mount.project_id || ' ' || workspace.session_id || ' ' || workspace.fs_root
               FROM workspaces AS workspace JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
              WHERE workspace.id = '{workspace_id}' AND mount.id = '{}' AND mount.lineage_id = '{MOUNT_ID}'",
            response.repo_mount_id
        )),
        Some(format!("{MOUNT_ID} {SESSION_ID} {}", other.display()))
    );
    assert_eq!(
        fixture.text(&format!(
            "SELECT state FROM worktrees WHERE id = '{LISTED_TREE_ID}'"
        )),
        Some("retired".to_owned())
    );
    assert!(tree.exists(), "the retired folder is left on disk");
    let check = LostFolderCheck::new(
        Arc::clone(&fixture.roots.reads),
        git.clone(),
        Arc::clone(&fixture.service.health),
        Arc::new(KeyedLock::new()),
        std::sync::Weak::new(),
    );
    let session_id = SessionId::new(SECOND_SESSION_ID).expect("the id is a UUID");
    let failed = check
        .refuse_lost_folder(session_id, None)
        .await
        .expect_err("the picked repository no longer lists this session's tree");
    let HandlerError::Refused(failed) = HandlerError::from(failed) else {
        panic!("a retired tree refuses the next send");
    };
    assert_eq!(failed.code, RefusalCode::SessionWorkingFolderMissing);
    assert_eq!(
        failed.detail,
        Some(Box::new(refusal_fields(
            SessionWorkingFolderMissingDetails {
                session_id,
                repo_mount_id: None,
                path: Some(
                    FilesystemPath::new(other.to_string_lossy().into_owned())
                        .expect("the path fits")
                ),
            }
        )))
    );
}

fn running_holder() -> RunningHolder {
    RunningHolder::Agent {
        agent_id: AgentId::new(RUNNING_AGENT_ID).expect("the id is a UUID"),
    }
}

fn refusal(error: RepoMountReattachError) -> DomainError {
    match HandlerError::from(error) {
        HandlerError::Refused(refusal) => refusal,
        other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
            panic!("the re-attach is refused, not {other:?}")
        }
    }
}

mod moved_captures;
