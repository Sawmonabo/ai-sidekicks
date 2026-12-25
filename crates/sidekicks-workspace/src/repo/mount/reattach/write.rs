//! The re-attach's one write: the running and holder checks tested again, the old mount's detach
//! and the new mount's insert with its owed first verdict, the workspaces' and listed trees' move,
//! the other trees' retirement, and for a move to a picked folder the project's folder and the
//! workspaces' paths inside the old root carried to the new one, with the old common folder
//! recorded for the carry of its captures after those the old mount still carried; and what the
//! committed write read back.

use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use rusqlite::types::Value;
use sidekicks_contracts::repo::mount::{
    ExecutionMode, RepoMountId, RepoMountState, WorkspaceId, WorkspaceState,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_store::database::statement::{
    StatementBindings, StatementResult, WriteStatement, json_list_binding, nullable_text_binding,
    text_binding,
};
use sidekicks_store::database::stored_column::returned_parsed;

use super::moved_captures::CAPTURES_MOVED_FROM_METADATA_PATH;
use crate::git::turn_snapshot::capture_folder::carry::CaptureMove;
use crate::git::worktree::rows::LIVE_WORKTREE_STATE_PREDICATE;
use crate::repo::mount::SELECT_IDENTITY_HOLDER_SQL;
use crate::repo::mount::health::SELECT_SESSIONS_ON_MOUNT_SQL;
use crate::repo::mount::health::first_verdict::{
    MOVED_SESSIONS_METADATA_PATH, REPLACED_REPO_MOUNT_METADATA_PATH,
};
use crate::repo::mount::service::detach::{MOUNT_CAN_TRANSFER, SELECT_NEWEST_RUN_SQL};
use crate::repo::root_resolver::vcs_type_of;
use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, COMMON_DIR_METADATA_PATH,
    LAST_ERROR_METADATA_PATH, PREPARING_WORKTREE_METADATA_PATH, ROOT_COMMIT_METADATA_PATH,
};

/// The position of the write's running check, whose refusal names the run that holds the project.
pub(super) const RUNNING_RUN_STATEMENT: usize = 0;
/// The position of the write's check for another mount of the repository.
pub(super) const IDENTITY_HOLDER_STATEMENT: usize = 1;
const MOVED_WORKSPACES_STATEMENT: usize = 2;
/// The position of the old mount's detach, which refuses once another call moved the mount.
pub(super) const DETACH_OLD_MOUNT_STATEMENT: usize = 3;
const INSERT_NEW_MOUNT_STATEMENT: usize = 4;
const UNLISTED_WORKTREES_STATEMENT: usize = 8;

/// Refuses the write if concurrent session changes would leave a notice missing or misplaced.
pub(super) fn moved_sessions_guard(
    new_mount: RepoMountId,
    sessions: &[SessionId],
) -> WriteStatement {
    WriteStatement {
        sql: format!(
            "SELECT 1 FROM repo_mounts WHERE id = @new_repo_mount_id
             AND metadata -> '{MOVED_SESSIONS_METADATA_PATH}' = @sessions"
        )
        .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@new_repo_mount_id", new_mount.text().as_str()),
            json_list_binding("@sessions", &sessions),
        ]),
        expected_row_count: Some(1),
    }
}

// The workspaces that move, read inside the write so the list and the move agree.
static SELECT_MOVED_WORKSPACES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id
   FROM workspaces
  WHERE repo_mount_id = @repo_mount_id AND state <> '{}'
  ORDER BY created_at, id",
        <&'static str>::from(WorkspaceState::Archived)
    )
});

// Compare-and-swap on the anchor the decision read: a concurrent re-attach or detach refuses it.
// The old row leaves `attached` first, since one root holds one attached row.
static DETACH_OLD_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET state = '{}', updated_at = @now
  WHERE id = @repo_mount_id AND state = '{}'
    AND json_extract(metadata, '{COMMON_DIR_METADATA_PATH}') IS @old_common_dir
    AND {no_pending}
    AND json_array_length(@live_worktrees) = (
        SELECT count(*) FROM worktrees WHERE repo_mount_id = @repo_mount_id AND {live})
    AND NOT EXISTS (
        SELECT 1 FROM json_each(@live_worktrees) AS expected
        LEFT JOIN worktrees ON worktrees.id = json_extract(expected.value, '$.id')
            AND worktrees.repo_mount_id = @repo_mount_id AND {transferable}
            AND worktrees.fs_root = json_extract(expected.value, '$.root')
            AND worktrees.git_registration = json_extract(expected.value, '$.registration')
            AND worktrees.pending_link IS json_extract(expected.value, '$.issued')
            AND worktrees.pending_rebuild IS json_extract(expected.value, '$.pending')
        WHERE worktrees.id IS NULL)",
        <&'static str>::from(RepoMountState::Detached),
        <&'static str>::from(RepoMountState::Attached),
        live = *LIVE_WORKTREE_STATE_PREDICATE,
        transferable = super::trees::transferable_tree(),
        no_pending = MOUNT_CAN_TRANSFER.as_str(),
    )
});

// The new mount takes the old one's machine, place, project and lineage at the folder bound,
// anchored on the repository there now, and owes its first verdict to each session on it, naming
// the old one to the sessions whose own workspaces move to it next; its project is answered for the
// service log.
static INSERT_NEW_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO repo_mounts (
    id, machine_id, local_path, canonical_root, place, vcs_type, origin, project_id, lineage_id,
    state, attached_at, updated_at, metadata
  )
  SELECT @new_repo_mount_id, machine_id, @local_path, @canonical_root, place, @vcs_type, origin,
         project_id, lineage_id, '{}', @now, @now,
         json_set('{{}}', '{COMMON_DIR_METADATA_PATH}', @common_dir,
                  '{ROOT_COMMIT_METADATA_PATH}', @root_commit,
                  '{REPLACED_REPO_MOUNT_METADATA_PATH}', @repo_mount_id,
                  '{MOVED_SESSIONS_METADATA_PATH}', json((
                    SELECT json_group_array(session_id) FROM ({}))))
    FROM repo_mounts
   WHERE id = @repo_mount_id
  RETURNING project_id",
        <&'static str>::from(RepoMountState::Attached),
        *SELECT_SESSIONS_ON_MOUNT_SQL
    )
});

static MOVE_WORKSPACES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
    SET repo_mount_id = @new_repo_mount_id, updated_at = @now
  WHERE repo_mount_id = @repo_mount_id AND state <> '{}'",
        <&'static str>::from(WorkspaceState::Archived)
    )
});

// A plain folder admits only its root, including for a session that had requested a worktree.
static BIND_PLAIN_FOLDER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
    SET execution_mode = '{}',
        fs_root = CASE WHEN fs_root IS NOT NULL THEN @canonical_root END,
        metadata = json_set(json_remove(metadata, '{PREPARING_WORKTREE_METADATA_PATH}'),
                            '{BOUND_ROOT_METADATA_PATH}', @canonical_root,
                            '{CHECKOUT_ROOT_METADATA_PATH}', @canonical_root)
  WHERE repo_mount_id = @new_repo_mount_id AND state <> '{}'",
        <&'static str>::from(ExecutionMode::BoundRoot),
        <&'static str>::from(WorkspaceState::Archived)
    )
});

// A moved workspace with a root waits, `preparing` with that root kept, until it is admitted
// again. Interrupted rebuilds keep the parked root so the gate resumes the
// pending checkout before allowing a run to bind.
static BEGIN_MOVED_PREPARATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE workspaces
    SET state = CASE WHEN execution_mode = '{provisioned}' AND EXISTS (
            SELECT 1 FROM worktrees AS tree
            WHERE tree.repo_mount_id = @repo_mount_id AND tree.fs_root = workspaces.fs_root
              AND tree.pending_rebuild IS NOT NULL)
          THEN '{lost}' ELSE '{}' END,
        metadata = json_remove(metadata, '{LAST_ERROR_METADATA_PATH}'),
        updated_at = @now
  WHERE repo_mount_id = @new_repo_mount_id AND state IN ('{}', '{}') AND fs_root IS NOT NULL",
        <&'static str>::from(WorkspaceState::Preparing),
        <&'static str>::from(WorkspaceState::Ready),
        <&'static str>::from(WorkspaceState::RootLost),
        lost = <&'static str>::from(WorkspaceState::RootLost),
        provisioned = <&'static str>::from(ExecutionMode::ProvisionedWorktree),
    )
});

// Carry only the exact registrations verified under the new mount.
static MOVE_LISTED_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees
    SET repo_mount_id = @new_repo_mount_id, updated_at = @now,
        git_registration = json_extract(listed.value, '$.after'),
        pending_rebuild = json_extract(listed.value, '$.pending'), pending_link = NULL
   FROM json_each(@listed_worktrees) AS listed
  WHERE repo_mount_id = @repo_mount_id AND {}
    AND worktrees.id = json_extract(listed.value, '$.id')
    AND worktrees.fs_root = json_extract(listed.value, '$.root')
    AND worktrees.git_registration = json_extract(listed.value, '$.before')",
        *LIVE_WORKTREE_STATE_PREDICATE
    )
});

// The live trees left on the old mount once the listed ones moved: the ones retired next, read in
// the same write so the events sent after it name exactly those.
static SELECT_UNLISTED_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, created_by_session_id FROM worktrees
  WHERE repo_mount_id = @repo_mount_id AND {}
  ORDER BY id",
        *LIVE_WORKTREE_STATE_PREDICATE
    )
});

// Every other live tree leaves the daemon's care: retired, and stamped cleaned in the same
// statement, so the sweep never removes its folder.
static RETIRE_UNLISTED_WORKTREES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees
    SET state = '{}', cleaned_at = @now, updated_at = @now
  WHERE repo_mount_id = @repo_mount_id AND {}",
        <&'static str>::from(WorktreeState::Retired),
        *LIVE_WORKTREE_STATE_PREDICATE
    )
});

// The project's folder follows its mount's root; unchanged by a re-attach in place.
const UPDATE_PROJECT_FOLDER_SQL: &str = "UPDATE projects
    SET folder_path = @canonical_root, updated_at = @now
  WHERE id = (SELECT project_id FROM repo_mounts WHERE id = @new_repo_mount_id)
    AND folder_path <> @canonical_root";

// Only an agreed rename takes the earlier moves forward. If the new move cannot carry them,
// the older record stays with its own mount until that earlier carry finishes.
static RECORD_CAPTURES_MOVED_FROM_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET metadata = json_set(metadata, '{CAPTURES_MOVED_FROM_METADATA_PATH}', json_insert(
          coalesce((SELECT metadata -> '{CAPTURES_MOVED_FROM_METADATA_PATH}'
                      FROM repo_mounts WHERE id = @repo_mount_id), '[]'),
          '$[#]', json(@capture_move)))
  WHERE id = @new_repo_mount_id"
    )
});

// The old mount's record, taken forward onto the new one above.
static CLEAR_TAKEN_CARRY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE repo_mounts
    SET metadata = json_remove(metadata, '{CAPTURES_MOVED_FROM_METADATA_PATH}')
  WHERE id = @repo_mount_id"
    )
});

// A moved workspace's paths inside the old root, carried to the new one; the root guard leaves a
// row whose root changed since it was read to its admission.
const REBASE_WORKSPACE_SQL: &str = "UPDATE workspaces
    SET fs_root = coalesce(@fs_root, fs_root), metadata = json_patch(metadata, @metadata_patch),
        updated_at = @now
  WHERE id = @workspace_id AND repo_mount_id = @new_repo_mount_id AND fs_root IS @read_fs_root";

/// One moved workspace whose stored paths sit inside the old root, with those paths in the new
/// root.
pub(super) struct RebasedWorkspace {
    /// The workspace.
    pub(super) workspace_id: WorkspaceId,
    /// Its root as read before the write.
    pub(super) read_fs_root: Option<String>,
    /// Its root in the new folder; `None` keeps the stored one.
    pub(super) fs_root: Option<String>,
    /// The metadata members that move, as the JSON object `json_patch` merges.
    pub(super) metadata_patch: String,
}

/// What the write's statements bind: each binds only the names its SQL holds.
pub(super) struct ReattachBindings {
    /// The mount re-attached.
    pub(super) repo_mount_id: RepoMountId,
    /// The mount that takes its place.
    pub(super) new_repo_mount_id: RepoMountId,
    /// The old mount's anchor, which the detach compares.
    pub(super) old_common_dir: Option<String>,
    /// The names this move can carry, absent when captures stay in place.
    pub(super) capture_move: Option<CaptureMove>,
    /// The repository's common folder now, the new mount's anchor.
    pub(super) common_dir: Option<String>,
    /// The new mount's path as entered: the old one's for a re-attach in place.
    pub(super) local_path: String,
    /// The new mount's root: the old one's for a re-attach in place.
    pub(super) canonical_root: String,
    /// The first commit of the repository there now, `None` while it has none.
    pub(super) root_commit: Option<String>,
    /// The workspaces whose paths move with the root; none for a re-attach in place.
    pub(super) rebased_workspaces: Vec<RebasedWorkspace>,
    /// The full set read before the move, including trees that will be retired.
    pub(super) live_worktrees: String,
    /// The paths and registrations that move.
    pub(super) listed_worktrees: Vec<serde_json::Value>,
    /// When the write happens.
    pub(super) now: WireInstant,
}

/// What the committed write read: the workspaces it moved and the trees it retired, each with the
/// session that made it, and the project the new mount serves.
pub(super) struct ReattachWritten {
    /// The workspaces moved, in creation order.
    pub(super) moved_workspaces: Vec<WorkspaceId>,
    /// The trees retired, each with the session that made it.
    pub(super) retired_worktrees: Vec<(WorktreeId, SessionId)>,
    /// The new mount's project, as stored.
    pub(super) project_id: Option<String>,
}

/// The re-attach's one write, in the order its statement positions name.
pub(super) fn reattach_statements(bindings: &ReattachBindings) -> Vec<WriteStatement> {
    let mount = text_binding("@repo_mount_id", bindings.repo_mount_id.text().as_str());
    let new_mount = text_binding(
        "@new_repo_mount_id",
        bindings.new_repo_mount_id.text().as_str(),
    );
    let now = text_binding("@now", bindings.now.as_str());
    let common_dir = nullable_text_binding("@common_dir", bindings.common_dir.as_deref());
    let canonical_root = text_binding("@canonical_root", &bindings.canonical_root);
    let statement = |sql: &'static str, bindings, expected_row_count| WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count,
    };
    let mut statements = vec![
        statement(SELECT_NEWEST_RUN_SQL.as_str(), vec![mount.clone()], Some(0)),
        statement(
            SELECT_IDENTITY_HOLDER_SQL.as_str(),
            vec![mount.clone(), common_dir.clone(), canonical_root.clone()],
            Some(0),
        ),
        statement(
            SELECT_MOVED_WORKSPACES_SQL.as_str(),
            vec![mount.clone()],
            None,
        ),
        statement(
            DETACH_OLD_MOUNT_SQL.as_str(),
            vec![
                mount.clone(),
                nullable_text_binding("@old_common_dir", bindings.old_common_dir.as_deref()),
                text_binding("@live_worktrees", &bindings.live_worktrees),
                now.clone(),
            ],
            Some(1),
        ),
        statement(
            INSERT_NEW_MOUNT_SQL.as_str(),
            vec![
                new_mount.clone(),
                mount.clone(),
                text_binding("@local_path", &bindings.local_path),
                canonical_root.clone(),
                common_dir,
                text_binding(
                    "@vcs_type",
                    <&'static str>::from(vcs_type_of(
                        bindings.common_dir.as_deref().map(Path::new),
                    )),
                ),
                nullable_text_binding("@root_commit", bindings.root_commit.as_deref()),
                now.clone(),
            ],
            Some(1),
        ),
        statement(
            MOVE_WORKSPACES_SQL.as_str(),
            vec![new_mount.clone(), mount.clone(), now.clone()],
            None,
        ),
        statement(
            BEGIN_MOVED_PREPARATION_SQL.as_str(),
            vec![new_mount.clone(), mount.clone(), now.clone()],
            None,
        ),
        statement(
            MOVE_LISTED_WORKTREES_SQL.as_str(),
            vec![
                new_mount.clone(),
                mount.clone(),
                now.clone(),
                json_list_binding("@listed_worktrees", &bindings.listed_worktrees),
            ],
            Some(bindings.listed_worktrees.len()),
        ),
        statement(
            SELECT_UNLISTED_WORKTREES_SQL.as_str(),
            vec![mount.clone()],
            None,
        ),
        statement(
            RETIRE_UNLISTED_WORKTREES_SQL.as_str(),
            vec![mount.clone(), now.clone()],
            None,
        ),
        statement(
            UPDATE_PROJECT_FOLDER_SQL,
            vec![canonical_root.clone(), new_mount.clone(), now.clone()],
            None,
        ),
    ];
    if bindings.common_dir.is_none() {
        statements.push(statement(
            BIND_PLAIN_FOLDER_SQL.as_str(),
            vec![new_mount.clone(), canonical_root],
            None,
        ));
    } else if let Some(step) = &bindings.capture_move {
        statements.push(statement(
            RECORD_CAPTURES_MOVED_FROM_SQL.as_str(),
            vec![
                new_mount.clone(),
                mount.clone(),
                text_binding(
                    "@capture_move",
                    &serde_json::to_string(step).expect("stored common folders are text"),
                ),
            ],
            Some(1),
        ));
        statements.push(statement(CLEAR_TAKEN_CARRY_SQL.as_str(), vec![mount], None));
    }
    // Last, so every statement position named above holds.
    statements.extend(bindings.rebased_workspaces.iter().map(|rebased| {
        statement(
            REBASE_WORKSPACE_SQL,
            vec![
                nullable_text_binding("@fs_root", rebased.fs_root.as_deref()),
                text_binding("@metadata_patch", &rebased.metadata_patch),
                now.clone(),
                text_binding("@workspace_id", rebased.workspace_id.text().as_str()),
                new_mount.clone(),
                nullable_text_binding("@read_fs_root", rebased.read_fs_root.as_deref()),
            ],
            None,
        )
    }));
    statements
}

/// What the committed write read back, each row in its typed facts. Fails for a row the contracts
/// refuse.
pub(super) fn read_written(
    results: &[StatementResult],
) -> Result<ReattachWritten, rusqlite::Error> {
    let rows = |index: usize| {
        results
            .get(index)
            .map_or(&[][..], |result| &result.rows[..])
    };
    let moved_workspaces = rows(MOVED_WORKSPACES_STATEMENT)
        .iter()
        .map(|row| returned_parsed(row, 0, WorkspaceId::new))
        .collect::<Result<_, _>>()?;
    let retired_worktrees = rows(UNLISTED_WORKTREES_STATEMENT)
        .iter()
        .map(|row| {
            let worktree_id = returned_parsed(row, 0, WorktreeId::new)?;
            let session_id = returned_parsed(row, 1, SessionId::new)?;
            Ok((worktree_id, session_id))
        })
        .collect::<Result<_, rusqlite::Error>>()?;
    let project_id = rows(INSERT_NEW_MOUNT_STATEMENT)
        .first()
        .and_then(|row| row.first())
        .and_then(|value| match value {
            Value::Text(project_id) => Some(project_id.clone()),
            Value::Null | Value::Integer(_) | Value::Real(_) | Value::Blob(_) => None,
        });
    Ok(ReattachWritten {
        moved_workspaces,
        retired_worktrees,
        project_id,
    })
}
