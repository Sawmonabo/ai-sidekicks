use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::params;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::folders::RepoMountMoveRequest;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{CAN_OPEN_INSIDE_UNREADABLE_FOLDER, is_superuser, make_unreadable};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::schema::session_directory::insert_session_row;

use super::{RUN_ID, ReattachFixture, SECOND_SESSION_ID};
use crate::execution_root::test_fixture::{MOUNT_ID, SESSION_ID};
use crate::git::process::test_repository::{git_in, make_test_repository};
use crate::git::process::{GitCall, GitRunner};
use crate::git::turn_snapshot::capture_folder::carry::CaptureMove;
use crate::git::turn_snapshot::capture_folder::{
    CAPTURES_SEGMENT, CaptureFolder, capture_folder_name, git_folder_argument, plain_capture_folder,
};
use crate::git::turn_snapshot::source::CheckoutIdentity;
use crate::repo::mount::reattach::moved_captures::UncarriedCaptures;
use crate::test_rows::{PARENT_ROWS_AT, project_and_mount_rows};

// Another project's mount, attached at the folder a moved project left, with a workspace of the
// moved project's session on it and a run of that session there.
const ANOTHER_MOUNT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e97";
const ANOTHER_WORKSPACE_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e99";
const ANOTHER_RUN_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e9a";

// A capture of the session's taken in the mount's repository before any move, with the session's
// workspace and the run context that names its common folder.
struct CapturedBeforeMove {
    owner: PathBuf,
    workspace_id: WorkspaceId,
    old_common: PathBuf,
    capture_folder: CaptureFolder,
    blob: String,
    head: String,
}

// A capture of the same session's in another project, taken in the repository attached at the moved
// project's old folder while the moved project's carry is pending.
struct AnotherProjectCapture {
    common: PathBuf,
    folder: PathBuf,
    blob: String,
}

// One session also has a workspace on an unrelated mount in the old location. Its new
// captures must stay there when a second move finishes the first one's interrupted carry.
#[tokio::test]
async fn a_capture_taken_before_two_moves_is_found_and_read_after_both() {
    let fixture = ReattachFixture::new().await;
    let captured = capture_before_a_move(&fixture).await;
    let scratch = fixture
        .roots
        .repository
        .parent()
        .expect("the scratch folder");
    let moved = scratch.join("moved");
    std::fs::rename(&fixture.roots.repository, &moved).expect("the repository moves");
    let first = fixture
        .move_to(MOUNT_ID, &moved)
        .await
        .expect("the project moves");
    stop_before_the_carry(&fixture, &captured, &moved.join(".git")).await;
    let another = capture_in_another_project(&fixture, &captured).await;

    let moved_again = scratch.join("moved-again");
    std::fs::rename(&moved, &moved_again).expect("the repository moves again");
    fixture
        .move_to(first.repo_mount_id.text().as_str(), &moved_again)
        .await
        .expect("the project moves again");
    let newest_common = moved_again.join(".git");
    assert_found_at(&fixture, &captured, &newest_common).await;
    let captures = captured.owner.join(CAPTURES_SEGMENT);
    let mut capture_folders: Vec<PathBuf> = std::fs::read_dir(&captures)
        .expect("the owner's captures folder lists")
        .map(|entry| entry.expect("an entry lists").path())
        .collect();
    capture_folders.sort();
    let newest_name = capture_folder_name(moved_lineage(), &newest_common)
        .await
        .expect("the newest common folder resolves");
    let mut expected = vec![captures.join(newest_name), another.folder.clone()];
    expected.sort();
    assert_eq!(capture_folders, expected);
    assert_kept_its_own(&fixture, &captured, &another).await;
    assert_eq!(
        fixture.roots.count(
            "SELECT count(*) FROM session_events
        WHERE json_extract(payload, '$.kind') = 'capturesLeftBehind'"
        ),
        0
    );
}

#[tokio::test]
async fn a_move_without_a_carry_leaves_old_captures_and_starts_new_ones() {
    let fixture = ReattachFixture::new().await;
    let captured = capture_before_a_move(&fixture).await;
    let rows = &fixture.roots.rows;
    insert_session_row(rows, SECOND_SESSION_ID, None, None);
    rows.execute(
        "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, state,
                                 created_at, updated_at)
         SELECT ?1, ?2, repo_mount_id, execution_mode, state, created_at, updated_at
           FROM workspaces WHERE id = ?3",
        params![
            ANOTHER_WORKSPACE_ID,
            SECOND_SESSION_ID,
            captured.workspace_id.to_string()
        ],
    )
    .expect("a second session works on this project");

    let old = &fixture.roots.repository;
    let scratch = old.parent().expect("the scratch folder");
    let moved = scratch.join("moved");
    std::fs::rename(old, &moved).expect("the repository moves");
    // On a host where directory permissions cannot block this process, a move from an
    // unborn Git repository to a plain folder also cannot carry the Git captures.
    let mut destination = moved.clone();
    let blocked = if is_superuser() || CAN_OPEN_INSIDE_UNREADABLE_FOLDER {
        rows.execute(
            "UPDATE repo_mounts SET metadata = json_remove(metadata, '$.rootCommit')",
            [],
        )
        .expect("the mount has no recorded first commit");
        destination = scratch.join("plain");
        std::fs::create_dir(&destination).expect("the plain destination is made");
        None
    } else {
        std::fs::create_dir(old).expect("a closed folder stands at the old location");
        Some(make_unreadable(old).expect("the old folder becomes inaccessible"))
    };
    fixture
        .move_to(MOUNT_ID, &destination)
        .await
        .expect("the project moves");
    drop(blocked);
    assert_eq!(records(&fixture, MOUNT_ID), 0);
    let repository = if destination == moved {
        destination.join(".git")
    } else {
        plain_capture_folder(&captured.owner, moved_lineage())
    };
    let fresh = CaptureFolder::open_or_create(
        &fixture.roots.git,
        None,
        &fixture.packing,
        &captured.owner,
        &repository,
        moved_lineage(),
    )
    .await
    .expect("new captures start immediately");
    assert!(fresh.is_made_in_this_run());
    assert_ne!(fresh.folder(), captured.capture_folder.folder());
    assert!(captured.capture_folder.folder().is_dir());
    fixture
        .service
        .carry_moved_captures(
            fixture
                .service
                .expect_moved_captures()
                .await
                .expect("a restart reads the moves"),
        )
        .await
        .expect("a restart has nothing left to carry");
    assert!(captured.capture_folder.folder().is_dir());
    for session in [SESSION_ID, SECOND_SESSION_ID] {
        let notices: i64 = rows
            .query_row(
                "SELECT count(*) FROM session_events WHERE type = 'session.notice.posted'
               AND session_id = ?1 AND json_extract(payload, '$.sessionId') = ?1
               AND json_extract(payload, '$.kind') = 'capturesLeftBehind'
               AND json_extract(payload, '$.path') = ?2",
                params![session, old.to_string_lossy()],
                |row| row.get(0),
            )
            .expect("the notices read");
        assert_eq!(notices, 1);
    }
}

// A move that commits while an older carry of the same mount is between its read and its write,
// and whose own carry reads the rows before that older write, leaves every row at the newest
// folder and no record: the older write is refused once the move took its record forward. Killed
// by an older write that rewrites the rows to the middle folder, which the newer carry then misses.
#[tokio::test]
async fn a_carry_a_newer_move_overtook_leaves_every_row_at_the_newest_folder() {
    let fixture = ReattachFixture::new().await;
    let captured = capture_before_a_move(&fixture).await;
    let scratch = fixture
        .roots
        .repository
        .parent()
        .expect("the repository sits in the scratch folder")
        .to_path_buf();
    let moved = scratch.join("moved");
    std::fs::rename(&fixture.roots.repository, &moved).expect("the repository moves");
    let first = fixture
        .move_to(MOUNT_ID, &moved)
        .await
        .expect("the mount follows its repository");
    let uncarried = stop_before_the_carry(&fixture, &captured, &moved.join(".git")).await;

    let older_paused = fixture.service.carry_write_pause.arm();
    let newer_paused = fixture.service.carry_write_pause.arm();
    let older = tokio::spawn({
        let service = Arc::clone(&fixture.service);
        async move { service.carry_moved_captures(uncarried).await }
    });
    older_paused
        .reached
        .await
        .expect("the older carry reaches its write");
    let moved_again = scratch.join("moved-again");
    std::fs::rename(&moved, &moved_again).expect("the repository moves again");
    let newer = tokio::spawn({
        let service = Arc::clone(&fixture.service);
        let request = RepoMountMoveRequest {
            repo_mount_id: first.repo_mount_id,
            local_path: FilesystemPath::new(moved_again.to_string_lossy().into_owned())
                .expect("the path is short"),
            place: None,
        };
        async move { service.move_to_folder(&request).await }
    });
    newer_paused
        .reached
        .await
        .expect("the newer move's carry reaches its write");
    older_paused
        .release
        .send(())
        .expect("the older carry waits");
    older
        .await
        .expect("the older carry ends")
        .expect("an overtaken carry writes nothing and fails nothing");
    newer_paused
        .release
        .send(())
        .expect("the newer carry waits");
    newer
        .await
        .expect("the newer move ends")
        .expect("the mount follows its repository again");

    assert_found_at(&fixture, &captured, &moved_again.join(".git")).await;
}

// What git printed, trimmed, for `arguments` against the capture folder with the repository's
// objects attached. Panics when git fails.
async fn capture_git(
    git: &GitRunner,
    capture_folder: &CaptureFolder,
    arguments: &[&str],
) -> String {
    let mut call = GitCall::read(
        [git_folder_argument(capture_folder.folder())]
            .into_iter()
            .chain(arguments.iter().map(OsString::from)),
    );
    for (name, value) in capture_folder.write_environment() {
        call = call.with_environment(name, value);
    }
    let output = git.run(None, call).await.expect("git answers");
    String::from_utf8(output.stdout)
        .expect("git prints UTF-8")
        .trim()
        .to_owned()
}

// The lineage of the moved project's mounts: its first mount's id, which every move keeps.
fn moved_lineage() -> RepoMountId {
    RepoMountId::new(MOUNT_ID).expect("the id is a UUID")
}

// The mounts of `project_id` still recording a carry of their captures.
fn records(fixture: &ReattachFixture, project_id: &str) -> i64 {
    fixture.roots.count(&format!(
        "SELECT count(*) FROM repo_mounts WHERE project_id = '{project_id}' \
         AND json_extract(metadata, '$.capturesMovedFrom') IS NOT NULL"
    ))
}

// Records the mount's first commit and a past run's context, and writes a file's words into the
// session's capture folder of the mount's repository.
async fn capture_before_a_move(fixture: &ReattachFixture) -> CapturedBeforeMove {
    let git = &fixture.roots.git;
    let workspace_id = fixture.roots.bind().await;
    let repository = fixture.roots.repository.clone();
    let head = git_in(git, &repository, &["rev-parse", "HEAD"]).await;
    let root_commit = git_in(git, &repository, &["rev-list", "--max-parents=0", "HEAD"]).await;
    let old_common = repository.join(".git");
    let identity = CheckoutIdentity::sample(git, None, &repository, &repository, Some(&old_common))
        .await
        .expect("the checkout is observed")
        .text();
    fixture
        .roots
        .rows
        .execute_batch(&format!(
            "UPDATE repo_mounts SET metadata = json_set(metadata, '$.rootCommit', '{root_commit}') \
             WHERE id = '{MOUNT_ID}';
             INSERT INTO branch_contexts (id, workspace_id, base_branch, head_branch, created_at, \
             updated_at) VALUES ('branch-context', '{workspace_id}', 'main', 'main', \
             '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}');
             INSERT INTO run_execution_contexts (run_id, session_id, workspace_id, \
             execution_mode, execution_root, checkout_root, git_common_dir, branch_context_id, \
             created_at, released_at, checkout_identity) \
             VALUES ('{RUN_ID}', '{SESSION_ID}', '{workspace_id}', 'boundRoot', '{root}', \
             '{root}', '{common}', 'branch-context', '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}', \
             '{identity}')",
            root = repository.to_string_lossy(),
            common = old_common.to_string_lossy(),
        ))
        .expect("the mount records its first commit and a past run its context");
    let owner = session_storage_folder(
        &fixture.roots.scratch.path().join("data"),
        &SessionId::new(SESSION_ID).expect("the id is a UUID"),
    );
    let captured_file = fixture.roots.scratch.path().join("captured.txt");
    std::fs::write(&captured_file, "the captured words").expect("the file is written");
    let capture_folder = CaptureFolder::open_or_create(
        git,
        None,
        &fixture.packing,
        &owner,
        &old_common,
        moved_lineage(),
    )
    .await
    .expect("the capture folder is made");
    let blob = capture_git(
        git,
        &capture_folder,
        &["hash-object", "-w", &captured_file.to_string_lossy()],
    )
    .await;
    CapturedBeforeMove {
        owner,
        workspace_id,
        old_common,
        capture_folder,
        blob,
        head,
    }
}

// Attaches another project's repository at the moved project's old folder, with a workspace of the
// captured session on it and a run whose context names the folder, and captures a file's words in
// that session's capture folder of it.
async fn capture_in_another_project(
    fixture: &ReattachFixture,
    captured: &CapturedBeforeMove,
) -> AnotherProjectCapture {
    let git = &fixture.roots.git;
    let repository = &fixture.roots.repository;
    let parent = repository
        .parent()
        .expect("the repository sits in the scratch folder");
    let name = repository.file_name().expect("the repository has a name");
    make_test_repository(git, parent, &name.to_string_lossy()).await;
    let common = repository.join(".git");
    let identity = CheckoutIdentity::sample(git, None, repository, repository, Some(&common))
        .await
        .expect("the other checkout is observed");
    for row in project_and_mount_rows(ANOTHER_MOUNT_ID, None) {
        fixture
            .roots
            .rows
            .execute_batch(&row)
            .expect("the other project and its mount are stored");
    }
    fixture
        .roots
        .rows
        .execute(
            "UPDATE repo_mounts SET local_path = ?1, canonical_root = ?1 WHERE id = ?2",
            params![repository.to_string_lossy(), ANOTHER_MOUNT_ID],
        )
        .expect("the other mount is at the old folder");
    fixture
        .roots
        .rows
        .execute(
            "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, state, \
             created_at, updated_at) \
             SELECT ?1, session_id, ?2, execution_mode, state, created_at, updated_at \
             FROM workspaces WHERE id = ?3",
            params![
                ANOTHER_WORKSPACE_ID,
                ANOTHER_MOUNT_ID,
                captured.workspace_id.to_string(),
            ],
        )
        .expect("the session works on the other mount too");
    fixture
        .roots
        .rows
        .execute(
            "INSERT INTO run_execution_contexts (run_id, session_id, workspace_id, \
             execution_mode, execution_root, checkout_root, git_common_dir, \
             branch_context_id, created_at, released_at, checkout_identity) \
             SELECT ?1, session_id, ?2, execution_mode, ?3, ?3, ?4, branch_context_id, \
             created_at, released_at, ?6 FROM run_execution_contexts WHERE run_id = ?5",
            params![
                ANOTHER_RUN_ID,
                ANOTHER_WORKSPACE_ID,
                repository.to_string_lossy(),
                common.to_string_lossy(),
                RUN_ID,
                identity.text(),
            ],
        )
        .expect("a run of the session there names the old folder");
    let capture_folder = CaptureFolder::open_or_create(
        git,
        None,
        &fixture.packing,
        &captured.owner,
        &common,
        another_lineage(),
    )
    .await
    .expect("the other project's capture folder opens");
    let folder_name = capture_folder_name(another_lineage(), &common)
        .await
        .expect("the old folder resolves again");
    let folder = captured.owner.join(CAPTURES_SEGMENT).join(folder_name);
    assert_eq!(
        capture_folder.folder(),
        folder,
        "the other project opens its own capture folder at the old folder in its own lineage"
    );
    let captured_file = fixture.roots.scratch.path().join("another.txt");
    std::fs::write(&captured_file, "the other project's words").expect("the file is written");
    let blob = capture_git(
        git,
        &capture_folder,
        &["hash-object", "-w", &captured_file.to_string_lossy()],
    )
    .await;
    AnotherProjectCapture {
        common,
        folder,
        blob,
    }
}

// The other project's lineage: its one mount's id.
fn another_lineage() -> RepoMountId {
    RepoMountId::new(ANOTHER_MOUNT_ID).expect("the id is a UUID")
}

// The other project's run still names the old folder, and its capture is found and read in its own
// capture folder at the old folder in its lineage, in the session's folder.
async fn assert_kept_its_own(
    fixture: &ReattachFixture,
    captured: &CapturedBeforeMove,
    another: &AnotherProjectCapture,
) {
    let git = &fixture.roots.git;
    assert_eq!(
        fixture.text(&format!(
            "SELECT git_common_dir FROM run_execution_contexts WHERE run_id = '{ANOTHER_RUN_ID}'"
        )),
        Some(another.common.to_string_lossy().into_owned())
    );
    let found = CaptureFolder::open_existing(
        &fixture.packing,
        &captured.owner,
        &another.common,
        another_lineage(),
    )
    .await
    .expect("the other project's captures folder reads")
    .expect("its capture folder is where it was made");
    assert_eq!(found.folder(), another.folder);
    assert_eq!(
        capture_git(git, &found, &["cat-file", "-p", &another.blob]).await,
        "the other project's words"
    );
}

// The move committed its two names, but the process stopped before renaming the folder.
async fn stop_before_the_carry(
    fixture: &ReattachFixture,
    captured: &CapturedBeforeMove,
    new_common: &Path,
) -> UncarriedCaptures {
    let step = CaptureMove::resolve(moved_lineage(), &captured.old_common, new_common)
        .await
        .expect("the capture names resolve");
    let record = serde_json::to_string(&[step]).expect("the move serializes");
    fixture
        .roots
        .rows
        .execute(
            "UPDATE repo_mounts SET metadata = json_set(metadata, '$.capturesMovedFrom', json(?1))
          WHERE state = 'attached'",
            params![record],
        )
        .expect("the move was committed");
    fixture
        .roots
        .rows
        .execute(
            "UPDATE run_execution_contexts SET git_common_dir = ?1",
            params![captured.old_common.to_string_lossy()],
        )
        .expect("the past run still names the old folder");
    let carried_name = capture_folder_name(moved_lineage(), new_common)
        .await
        .expect("the name resolves");
    std::fs::rename(
        captured.owner.join(CAPTURES_SEGMENT).join(carried_name),
        captured.capture_folder.folder(),
    )
    .expect("the capture folder still has the old name");
    fixture
        .service
        .expect_moved_captures()
        .await
        .expect("the start holds the carry before anything captures")
}

// The carry is done: the run's context names `common`, no mount records a carry, the session's
// workspace is on a mount of the moved project's lineage, and the capture is found and read at
// `common`'s capture folder in that lineage with the repository's history.
async fn assert_found_at(fixture: &ReattachFixture, captured: &CapturedBeforeMove, common: &Path) {
    let git = &fixture.roots.git;
    assert_eq!(
        fixture.text(&format!(
            "SELECT git_common_dir FROM run_execution_contexts WHERE run_id = '{RUN_ID}'"
        )),
        Some(common.to_string_lossy().into_owned())
    );
    assert_eq!(records(fixture, MOUNT_ID), 0);
    assert_eq!(
        fixture.text(&format!(
            "SELECT mount.lineage_id FROM workspaces AS workspace \
             JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id \
             WHERE workspace.id = '{}'",
            captured.workspace_id
        )),
        Some(MOUNT_ID.to_owned()),
        "every move keeps the lineage"
    );
    let found =
        CaptureFolder::open_existing(&fixture.packing, &captured.owner, common, moved_lineage())
            .await
            .expect("the captures folder reads")
            .expect("the capture folder is found at the new folder");
    assert_eq!(
        capture_git(git, &found, &["cat-file", "-p", &captured.blob]).await,
        "the captured words"
    );
    assert_eq!(
        capture_git(git, &found, &["cat-file", "-t", &captured.head]).await,
        "commit"
    );
}
