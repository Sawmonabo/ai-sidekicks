//! The `removed_worktrees` table as the kept worktrees' store writes and reads it: each write's
//! statement, and the reads of a kept copy's row, of the mounts its repository is on and of the
//! trees put back from it.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params};
use sidekicks_contracts::free_form_string::{FILE_PATH_MAX_LEN, FilesystemPath};
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_contracts::worktree::lifecycle::{RemovedWorktreeId, WorktreeId, WorktreeState};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{
    optional_text_column, place_column, safe_int_column, text_column,
};

use crate::git::worktree::kept_copy::KeptWorktreeState;
use crate::git::worktree::put_back::{PutBackBranch, PutBackMark};
use crate::git::worktree::rows::{
    UNRELEASED_RUN_IN_WORKTREE_SQL, WorktreeRow, is_standing, live_worktree_state_predicate,
    standing_worktree_state_predicate,
};
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, TreeRegistration};
use crate::row_guards::COMMON_DIR_METADATA_PATH;

// Sharing a folder name cannot authorize a discard. Check the attachment and
// registration in each write, including after a long move or an interruption.
static STANDING: LazyLock<String> = LazyLock::new(|| {
    format!(
        "CASE WHEN {} THEN 1 WHEN tree.state = '{}' THEN 0 END",
        standing_worktree_state_predicate("tree"),
        <&'static str>::from(WorktreeState::Retired),
    )
});

// Readiness may change during a keep. Creating and failed trees never match.
fn standing_value(state: WorktreeState) -> Value {
    if is_standing(state) || state == WorktreeState::Retired {
        Value::Integer(i64::from(is_standing(state)))
    } else {
        Value::Null
    }
}

static REGISTRATION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "tree.git_registration = @registration
         AND {} = @standing
         AND json_extract(mount.metadata, @common_path) = @common
         AND mount.place IS @place AND mount.state = @attached",
        STANDING.as_str()
    )
});

static SELECT_REGISTRATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(mount.metadata, ?1), tree.git_registration
           FROM worktrees AS tree JOIN repo_mounts AS mount ON mount.id = tree.repo_mount_id
          WHERE tree.id = ?2 AND tree.repo_mount_id = ?3
            AND tree.fs_root = ?4 AND mount.place IS ?5 AND mount.state = ?6
            AND tree.cleaned_at IS NULL AND {} = ?7 AND tree.git_registration = ?8
            AND tree.pending_rebuild IS NULL",
        STANDING.as_str()
    )
});

// Written before anything it lists is made. No removal time or saved state yet.
static INSERT_PENDING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO removed_worktrees (
    id, mount_id, project_id, created_by_session_id, worktree_name, original_path, kept_path,
    branch, base_ref, original_worktree_id
  )
  SELECT @id, mount.id, mount.project_id, @created_by_session_id, @worktree_name,
         @original_path, @kept_path, @branch, @base_ref, @worktree_id
    FROM repo_mounts AS mount JOIN worktrees AS tree ON tree.repo_mount_id = mount.id
   WHERE mount.id = @mount_id AND tree.id = @worktree_id
     AND tree.fs_root = @original_path AND tree.cleaned_at IS NULL
     AND tree.pending_rebuild IS NULL AND NOT EXISTS ({running})
     AND NOT EXISTS (SELECT 1 FROM removed_worktrees
                      WHERE original_worktree_id = tree.id AND removed_at IS NULL)
     AND {}",
        REGISTRATION.as_str(),
        running = UNRELEASED_RUN_IN_WORKTREE_SQL.as_str(),
    )
});

static REGISTERED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "EXISTS (
      SELECT 1 FROM worktrees AS tree JOIN repo_mounts AS mount ON mount.id = tree.repo_mount_id
       WHERE tree.id = removed_worktrees.original_worktree_id
         AND tree.repo_mount_id = removed_worktrees.mount_id
         AND tree.fs_root = removed_worktrees.original_path
         AND {}
    )",
        REGISTRATION.as_str()
    )
});

// A verified checkout recreated across volumes takes its old slot only after
// the service records its new directory identity under the pending discard.
static RETURN_CHECKOUT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees SET git_registration = @returned, updated_at = @now
          WHERE cleaned_at IS NULL AND pending_rebuild IS NULL
            AND id = (SELECT original_worktree_id FROM removed_worktrees
                       WHERE id = @id AND removed_at IS NULL AND {})",
        REGISTERED.as_str()
    )
});

// A detached HEAD keeps the tree's own branch for the list.
static RECORD_KEPT_STATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE removed_worktrees SET head_commit = @head_commit,
         branch = coalesce(@branch, branch), is_on_branch = @branch IS NOT NULL,
         record_folder = @record_folder
  WHERE id = @id AND removed_at IS NULL AND {}",
        REGISTERED.as_str()
    )
});

const FINISH_SQL: &str = "UPDATE removed_worktrees SET removed_at = @removed_at
  WHERE id = @id AND removed_at IS NULL";

static FINISH_RETIREMENT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("{FINISH_SQL} AND {}", REGISTERED.as_str()));

// Links the kept copy to the tree put back, in the put-back's own write, and clears the put-back's
// mark. A rebuild moves the link from the unreadable tree it read, compared and swapped here.
const MARK_RESTORED_SQL: &str = "UPDATE removed_worktrees SET restored_worktree_id = @worktree_id,
         restoring_to = NULL, restoring_record = NULL, restoring_branch = NULL,
         restoring_branch_commit = NULL
  WHERE id = @id AND restored_worktree_id IS @read_restored_worktree_id
    AND restoring_to = @target AND EXISTS (
         SELECT 1 FROM repo_mounts AS mount WHERE mount.id = @mount
           AND mount.state = @attached AND mount.project_id = removed_worktrees.project_id
           AND mount.place IS @place AND mount.canonical_root = @root
           AND json_extract(mount.metadata, @common_path) = @common
    )";

// What a put-back is doing, written before its tree moves, only while the copy is linked as the
// put-back read it.
const MARK_PUT_BACK_SQL: &str = "UPDATE removed_worktrees SET restoring_to = @restoring_to,
         restoring_record = @restoring_record, restoring_branch = @restoring_branch,
         restoring_branch_commit = @restoring_branch_commit
  WHERE id = @id AND restoring_to IS NULL
    AND restored_worktree_id IS @read_restored_worktree_id";

const CLEAR_PUT_BACK_MARK_SQL: &str = "UPDATE removed_worktrees SET restoring_to = NULL,
         restoring_record = NULL, restoring_branch = NULL, restoring_branch_commit = NULL
  WHERE id = @id";

const DELETE_ROW_SQL: &str = "DELETE FROM removed_worktrees WHERE id = @id";

const FORGET_PENDING_SQL: &str =
    "DELETE FROM removed_worktrees WHERE id = @id AND removed_at IS NULL";

const RECORD_SIZE_SQL: &str = "UPDATE removed_worktrees SET size_bytes = @size_bytes,
         size_read_at = @size_read_at
  WHERE id = @id";

/// The kept copies whose put-back a crash cut short.
pub(crate) const SELECT_INTERRUPTED_PUT_BACK_IDS_SQL: &str = "SELECT id FROM removed_worktrees
  WHERE restoring_to IS NOT NULL ORDER BY id";

/// The kept copies whose discard finished.
pub(crate) const SELECT_LISTED_IDS_SQL: &str = "SELECT id FROM removed_worktrees
  WHERE removed_at IS NOT NULL ORDER BY id";

/// The kept copies of trees put back, whose deletion a crash or a failure left undone.
pub(crate) const SELECT_RESTORED_IDS_SQL: &str = "SELECT id FROM removed_worktrees
  WHERE restored_worktree_id IS NOT NULL ORDER BY id";

// The columns `removed_worktree_of` reads, in its order, for a query naming the table `kept` and
// the mount the copy was made on `mount`.
const REMOVED_WORKTREE_COLUMNS: &str = "kept.id, kept.mount_id, kept.project_id,
  kept.created_by_session_id, kept.worktree_name, kept.original_path, kept.kept_path, kept.branch,
  kept.is_on_branch, kept.base_ref, kept.head_commit, kept.record_folder, kept.removed_at,
  kept.size_bytes, kept.size_read_at, kept.restored_worktree_id, kept.restoring_to,
  kept.restoring_record, kept.restoring_branch, kept.restoring_branch_commit, mount.place,
  kept.original_worktree_id";

const LISTED_FROM: &str = "FROM removed_worktrees AS kept
  JOIN repo_mounts AS mount ON mount.id = kept.mount_id";

static SELECT_ALL_LISTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {REMOVED_WORKTREE_COLUMNS} {LISTED_FROM}
  WHERE kept.removed_at IS NOT NULL ORDER BY kept.removed_at DESC, kept.id"
    )
});

static SELECT_PROJECT_LISTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {REMOVED_WORKTREE_COLUMNS} {LISTED_FROM}
  WHERE kept.project_id = ? AND kept.removed_at IS NOT NULL
  ORDER BY kept.removed_at DESC, kept.id"
    )
});

static SELECT_ONE_LISTED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {REMOVED_WORKTREE_COLUMNS} {LISTED_FROM}
  WHERE kept.id = ? AND kept.removed_at IS NOT NULL"
    )
});

// The columns `mount_of` reads, in its order.
static MOUNT_COLUMNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "repo_mounts.id, repo_mounts.canonical_root,
  json_extract(repo_mounts.metadata, '{COMMON_DIR_METADATA_PATH}'), repo_mounts.place"
    )
});

// The project's mount now, which a detach and re-attach may have replaced since the discard.
static SELECT_PROJECT_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM repo_mounts WHERE project_id = ? AND state = '{}'",
        MOUNT_COLUMNS.as_str(),
        <&'static str>::from(RepoMountState::Attached)
    )
});

// The mount the discard was made on, attached or not: its repository holds the pins.
static SELECT_MOUNT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM repo_mounts WHERE id = ?",
        MOUNT_COLUMNS.as_str()
    )
});

// The mount a kept copy's discard was made on, for a discard a crash cut short.
static SELECT_MOUNT_OF_KEPT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {} FROM repo_mounts JOIN removed_worktrees AS kept ON kept.mount_id = repo_mounts.id
  WHERE kept.id = ?",
        MOUNT_COLUMNS.as_str()
    )
});

// No row for a tree gone through its own removal or a session purge.
static SELECT_LIVE_TREE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT wt.fs_root, mount.place
  FROM worktrees AS wt JOIN repo_mounts AS mount ON mount.id = wt.repo_mount_id
  WHERE wt.id = ? AND {}",
        live_worktree_state_predicate("wt")
    )
});

// A retired tree's folder the cleanup still owns: a put-back there would be taken for it.
static SELECT_UNCLEANED_RETIRED_AT_FOLDER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM worktrees AS tree JOIN repo_mounts AS mount ON tree.repo_mount_id = mount.id
 WHERE mount.place IS ? AND tree.fs_root = ? AND tree.state = '{}' AND cleaned_at IS NULL LIMIT 1",
        <&'static str>::from(WorktreeState::Retired)
    )
});

/// What one discard keeps, for the row it writes before it makes anything the row lists.
#[derive(Clone, Debug)]
pub(crate) struct KeptWorktreeRecord {
    /// The kept copy.
    pub(crate) removed_worktree_id: RemovedWorktreeId,
    /// The tree being discarded, as its row stands.
    pub(crate) worktree: WorktreeRow,
    /// The registration the original checkout was verified against.
    pub(crate) registered: RegisteredWorktree,
    /// Where the original worktree lives.
    pub(crate) place: Option<Place>,
    /// Where its kept copy goes.
    pub(crate) kept_folder: PathBuf,
}

/// A listed kept copy's row, with the place of the mount it was made on.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct RemovedWorktreeRow {
    /// The kept copy.
    pub(crate) removed_worktree_id: RemovedWorktreeId,
    /// The original tree, also named on every session swept out of it.
    pub(crate) original_worktree_id: WorktreeId,
    /// The mount the discard was made on.
    pub(crate) mount_id: RepoMountId,
    /// Its project.
    pub(crate) project_id: ProjectId,
    /// The session that made the tree, carried to the tree a put-back makes.
    pub(crate) created_by_session_id: SessionId,
    /// The tree's name.
    pub(crate) worktree_name: FreeFormText<FILE_PATH_MAX_LEN>,
    /// Where the tree lived.
    pub(crate) original_path: FilesystemPath,
    /// The kept folder under the project's `.removed/`.
    pub(crate) kept_path: FilesystemPath,
    /// The branch the kept HEAD names, or in a rebase the one being rebased; else the tree's own.
    pub(crate) branch: GitRefName,
    /// Whether `branch` is the one the kept HEAD names.
    pub(crate) is_on_branch: bool,
    /// The tree's base, carried to its put-back.
    pub(crate) base_ref: GitRefName,
    /// The commit the tree stood on.
    pub(crate) head_commit: GitObjectId,
    /// Git's record of the tree as git named it at the discard.
    pub(crate) record_folder: FilesystemPath,
    /// When the tree was removed.
    pub(crate) removed_at: WireInstant,
    /// The kept copy's size in bytes, `None` until read.
    pub(crate) size_bytes: Option<SafeInt<0>>,
    /// When its size was read.
    pub(crate) size_read_at: Option<WireInstant>,
    /// The tree put back from this copy, once one is.
    pub(crate) restored_worktree_id: Option<WorktreeId>,
    /// What a put-back a crash cut short was doing.
    pub(crate) put_back_mark: Option<PutBackMark>,
    /// Where the project of the mount the discard was made on lives.
    pub(crate) place: Option<Place>,
}

/// A repository mount as the store reads it.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(crate) struct KeptCopyMount {
    /// The mount.
    pub(crate) id: RepoMountId,
    /// The repository's main checkout.
    pub(crate) canonical_root: FilesystemPath,
    /// The repository's git common folder, its identity; `None` for a mount that records none.
    pub(crate) common_folder: Option<PathBuf>,
    /// Where the mount's project lives.
    pub(crate) place: Option<Place>,
}

/// The statement writing a discard's row before anything it lists is made.
pub(crate) fn insert_pending_statement(record: &KeptWorktreeRecord) -> WriteStatement {
    let fs_root = record.worktree.fs_root.as_str();
    let worktree_name = Path::new(fs_root)
        .file_name()
        .expect("a tree's folder ends in its name")
        .to_string_lossy();
    statement(
        &INSERT_PENDING_SQL,
        capture_bindings(
            record,
            [
                id_binding(&record.removed_worktree_id),
                text_binding("@mount_id", record.worktree.repo_mount_id.text().as_str()),
                text_binding(
                    "@created_by_session_id",
                    record.worktree.created_by_session_id.text().as_str(),
                ),
                text_binding("@worktree_id", record.worktree.id.text().as_str()),
                text_binding("@worktree_name", &worktree_name),
                text_binding("@original_path", fs_root),
                text_binding("@kept_path", &record.kept_folder.to_string_lossy()),
                text_binding("@branch", record.worktree.branch_name.as_str()),
                text_binding("@base_ref", record.worktree.base_ref.as_str()),
            ],
        ),
        Some(1),
    )
}

/// The statement filling in what the kept copy records, before the tree moves.
pub(crate) fn record_kept_state_statement(
    record: &KeptWorktreeRecord,
    state: &KeptWorktreeState,
) -> WriteStatement {
    statement(
        &RECORD_KEPT_STATE_SQL,
        capture_bindings(
            record,
            [
                id_binding(&record.removed_worktree_id),
                text_binding("@head_commit", state.head_commit.as_str()),
                nullable_text_binding("@branch", state.branch.as_deref()),
                text_binding("@record_folder", &state.record_folder.to_string_lossy()),
            ],
        ),
        Some(1),
    )
}

fn capture_bindings(
    record: &KeptWorktreeRecord,
    bindings: impl IntoIterator<Item = (Cow<'static, str>, Value)>,
) -> Vec<(Cow<'static, str>, Value)> {
    registered_bindings(
        &record.registered,
        record.place.as_ref(),
        record.worktree.state,
        bindings,
    )
}

fn registered_bindings(
    registered: &RegisteredWorktree,
    place: Option<&Place>,
    state: WorktreeState,
    bindings: impl IntoIterator<Item = (Cow<'static, str>, Value)>,
) -> Vec<(Cow<'static, str>, Value)> {
    let mut values = vec![
        text_binding("@registration", &registered.registration.text()),
        (Cow::Borrowed("@standing"), standing_value(state)),
        text_binding("@common_path", COMMON_DIR_METADATA_PATH),
        text_binding("@common", &registered.common.to_string_lossy()),
        (Cow::Borrowed("@place"), place_value(place)),
        text_binding("@attached", <&'static str>::from(RepoMountState::Attached)),
    ];
    values.extend(bindings);
    values
}

/// Rebinds the pending original to the verified checkout that will reclaim it.
pub(super) fn return_checkout_statement(
    id: &RemovedWorktreeId,
    prior: &RegisteredWorktree,
    place: Option<&Place>,
    state: WorktreeState,
    returned: &TreeRegistration,
) -> WriteStatement {
    statement(
        &RETURN_CHECKOUT_SQL,
        registered_bindings(
            prior,
            place,
            state,
            [
                id_binding(id),
                text_binding("@returned", &returned.text()),
                text_binding("@now", WireInstant::now().as_str()),
            ],
        ),
        Some(1),
    )
}

/// Lists the copy only if the row being retired or marked clean still owns the record.
pub(crate) fn finish_retirement_statement(
    id: &RemovedWorktreeId,
    registered: &RegisteredWorktree,
    place: Option<&Place>,
) -> WriteStatement {
    statement(
        &FINISH_RETIREMENT_SQL,
        registered_bindings(
            registered,
            place,
            WorktreeState::Retired,
            finish_bindings(id),
        ),
        Some(1),
    )
}

fn finish_bindings(id: &RemovedWorktreeId) -> [(Cow<'static, str>, Value); 2] {
    [
        id_binding(id),
        text_binding("@removed_at", WireInstant::now().as_str()),
    ]
}

/// Lists the copy alone, without changing any worktree row.
pub(crate) fn finish_statement(removed_worktree_id: &RemovedWorktreeId) -> WriteStatement {
    statement(
        FINISH_SQL,
        finish_bindings(removed_worktree_id).into(),
        Some(1),
    )
}

/// The statement marking the kept copy with what a put-back does, while the copy is linked to
/// `read_restored_worktree_id` as the put-back read it.
pub(crate) fn mark_put_back_statement(
    removed_worktree_id: &RemovedWorktreeId,
    read_restored_worktree_id: Option<&WorktreeId>,
    mark: &PutBackMark,
) -> WriteStatement {
    let new_branch = mark.new_branch.as_ref();
    statement(
        MARK_PUT_BACK_SQL,
        vec![
            id_binding(removed_worktree_id),
            restored_worktree_binding("@read_restored_worktree_id", read_restored_worktree_id),
            text_binding("@restoring_to", &mark.target_folder.to_string_lossy()),
            text_binding("@restoring_record", &mark.record_folder.to_string_lossy()),
            nullable_text_binding(
                "@restoring_branch",
                new_branch.map(|branch| branch.name.as_str()),
            ),
            nullable_text_binding(
                "@restoring_branch_commit",
                new_branch.map(|branch| branch.commit.as_str()),
            ),
        ],
        Some(1),
    )
}

/// The statement clearing the kept copy's put-back mark.
pub(crate) fn clear_put_back_mark_statement(
    removed_worktree_id: &RemovedWorktreeId,
) -> WriteStatement {
    statement(
        CLEAR_PUT_BACK_MARK_SQL,
        vec![id_binding(removed_worktree_id)],
        Some(1),
    )
}

/// The statement linking the kept copy to `worktree_id`, the tree put back, and clearing its
/// mark, while the copy is linked to `read_restored_worktree_id` as the put-back read it.
pub(crate) fn mark_restored_statement(
    removed_worktree_id: &RemovedWorktreeId,
    worktree_id: &WorktreeId,
    read_restored_worktree_id: Option<&WorktreeId>,
    mount: &KeptCopyMount,
    target: &Path,
) -> WriteStatement {
    statement(
        MARK_RESTORED_SQL,
        vec![
            id_binding(removed_worktree_id),
            text_binding("@worktree_id", worktree_id.text().as_str()),
            text_binding("@mount", mount.id.text().as_str()),
            text_binding("@target", &target.to_string_lossy()),
            text_binding("@root", mount.canonical_root.as_str()),
            text_binding("@attached", <&'static str>::from(RepoMountState::Attached)),
            text_binding("@common_path", COMMON_DIR_METADATA_PATH),
            nullable_text_binding(
                "@common",
                mount
                    .common_folder
                    .as_ref()
                    .map(|path| path.to_string_lossy())
                    .as_deref(),
            ),
            (Cow::Borrowed("@place"), place_value(mount.place.as_ref())),
            restored_worktree_binding("@read_restored_worktree_id", read_restored_worktree_id),
        ],
        Some(1),
    )
}

/// The statement deleting the kept copy's row, the last step of its deletion.
pub(crate) fn delete_row_statement(removed_worktree_id: &RemovedWorktreeId) -> WriteStatement {
    statement(
        DELETE_ROW_SQL,
        vec![id_binding(removed_worktree_id)],
        Some(1),
    )
}

/// The statement deleting the row of a kept copy whose tree never moved.
pub(crate) fn forget_pending_statement(removed_worktree_id: &RemovedWorktreeId) -> WriteStatement {
    statement(
        FORGET_PENDING_SQL,
        vec![id_binding(removed_worktree_id)],
        Some(1),
    )
}

/// The statement recording the kept copy's size, read now.
pub(crate) fn record_size_statement(
    removed_worktree_id: &RemovedWorktreeId,
    size_bytes: SafeInt<0>,
) -> WriteStatement {
    statement(
        RECORD_SIZE_SQL,
        vec![
            id_binding(removed_worktree_id),
            (
                Cow::Borrowed("@size_bytes"),
                Value::Integer(i64::from(size_bytes)),
            ),
            text_binding("@size_read_at", WireInstant::now().as_str()),
        ],
        None,
    )
}

fn statement(
    sql: &'static str,
    bindings: Vec<(Cow<'static, str>, Value)>,
    expected_row_count: Option<usize>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(bindings),
        expected_row_count,
    }
}

fn id_binding(removed_worktree_id: &RemovedWorktreeId) -> (Cow<'static, str>, Value) {
    text_binding("@id", removed_worktree_id.text().as_str())
}

fn restored_worktree_binding(
    name: &'static str,
    worktree_id: Option<&WorktreeId>,
) -> (Cow<'static, str>, Value) {
    let text = worktree_id.map(WorktreeId::text);
    nullable_text_binding(name, text.as_ref().map(UuidText::as_str))
}

/// The listed kept copies, newest first: one project's, or every project's. Fails with SQLite's
/// error, or a conversion failure for a stored value that does not read as its type.
pub(crate) fn query_listed(
    connection: &Connection,
    project_id: Option<&ProjectId>,
) -> rusqlite::Result<Vec<RemovedWorktreeRow>> {
    match project_id {
        Some(project_id) => connection
            .prepare_cached(&SELECT_PROJECT_LISTED_SQL)?
            .query_map(params![project_id.text().as_str()], removed_worktree_of)?
            .collect(),
        None => connection
            .prepare_cached(&SELECT_ALL_LISTED_SQL)?
            .query_map([], removed_worktree_of)?
            .collect(),
    }
}

/// The listed kept copy `removed_worktree_id`, `None` when none is. Fails as [`query_listed`].
pub(crate) fn query_listed_one(
    connection: &Connection,
    removed_worktree_id: &RemovedWorktreeId,
) -> rusqlite::Result<Option<RemovedWorktreeRow>> {
    connection
        .prepare_cached(&SELECT_ONE_LISTED_SQL)?
        .query_row(
            params![removed_worktree_id.text().as_str()],
            removed_worktree_of,
        )
        .optional()
}

/// The kept copy ids one of the id listings (`SELECT_*_IDS_SQL`) answers. Fails as
/// [`query_listed`].
pub(crate) fn query_ids(
    connection: &Connection,
    sql: &'static str,
) -> rusqlite::Result<Vec<RemovedWorktreeId>> {
    connection
        .prepare_cached(sql)?
        .query_map([], |row| {
            text_column(row, 0, |text| RemovedWorktreeId::new(&text))
        })?
        .collect()
}

/// The repository and record name of this tree, live or retired. Fails if the original
/// row has moved, lost its registration or changed its mount or place.
pub(crate) fn query_registration(
    connection: &Connection,
    tree: &WorktreeRow,
    place: Option<&Place>,
) -> rusqlite::Result<RegisteredWorktree> {
    connection
        .prepare_cached(&SELECT_REGISTRATION_SQL)?
        .query_row(
            params![
                COMMON_DIR_METADATA_PATH,
                tree.id.text().as_str(),
                tree.repo_mount_id.text().as_str(),
                tree.fs_root.as_str(),
                place_value(place),
                <&'static str>::from(RepoMountState::Attached),
                standing_value(tree.state),
                tree.registration.as_ref().map(TreeRegistration::text),
            ],
            |row| {
                Ok(RegisteredWorktree {
                    common: PathBuf::from(row.get::<_, String>(0)?),
                    registration: text_column(row, 1, TreeRegistration::parse)?,
                })
            },
        )
}

/// The project's attached mount, `None` when it has none. Fails as [`query_listed`].
pub(crate) fn query_project_mount(
    connection: &Connection,
    project_id: &ProjectId,
) -> rusqlite::Result<Option<KeptCopyMount>> {
    connection
        .prepare_cached(&SELECT_PROJECT_MOUNT_SQL)?
        .query_row(params![project_id.text().as_str()], mount_of)
        .optional()
}

/// The mount `mount_id`, attached or not, `None` when none is. Fails as [`query_listed`].
pub(crate) fn query_mount(
    connection: &Connection,
    mount_id: &RepoMountId,
) -> rusqlite::Result<Option<KeptCopyMount>> {
    connection
        .prepare_cached(&SELECT_MOUNT_SQL)?
        .query_row(params![mount_id.text().as_str()], mount_of)
        .optional()
}

/// The mount the discard of `removed_worktree_id` was made on, listed or not. Fails as
/// [`query_listed`].
pub(crate) fn query_mount_of_kept_copy(
    connection: &Connection,
    removed_worktree_id: &RemovedWorktreeId,
) -> rusqlite::Result<Option<KeptCopyMount>> {
    connection
        .prepare_cached(&SELECT_MOUNT_OF_KEPT_SQL)?
        .query_row(params![removed_worktree_id.text().as_str()], mount_of)
        .optional()
}

/// The folder and place of the live tree `worktree_id`, `None` once it went through its own
/// removal. Fails as [`query_listed`].
pub(crate) fn query_live_tree(
    connection: &Connection,
    worktree_id: &WorktreeId,
) -> rusqlite::Result<Option<(FilesystemPath, Option<Place>)>> {
    connection
        .prepare_cached(&SELECT_LIVE_TREE_SQL)?
        .query_row(params![worktree_id.text().as_str()], |row| {
            Ok((
                text_column(row, 0, FilesystemPath::new)?,
                place_column(row, 1)?,
            ))
        })
        .optional()
}

/// Whether a retired tree whose folder the cleanup still owns stands at `folder`, compared as
/// stored. Fails with SQLite's error.
pub(crate) fn query_is_uncleaned_retired_at(
    connection: &Connection,
    place: Option<&Place>,
    folder: &str,
) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(&SELECT_UNCLEANED_RETIRED_AT_FOLDER_SQL)?
        .exists(params![place_value(place), folder])
}

fn removed_worktree_of(row: &Row<'_>) -> rusqlite::Result<RemovedWorktreeRow> {
    let restoring_branch = match (
        row.get::<_, Option<String>>(18)?,
        optional_text_column(row, 19, |text| {
            GitObjectId::new(text).ok_or(StoredObjectIdInvalid)
        })?,
    ) {
        (Some(name), Some(commit)) => Some(PutBackBranch { name, commit }),
        // The table's checks set both or neither.
        (Some(_), None) | (None, _) => None,
    };
    let put_back_mark = match (
        optional_text_column(row, 16, FilesystemPath::new)?,
        optional_text_column(row, 17, FilesystemPath::new)?,
    ) {
        (Some(target_folder), Some(record_folder)) => Some(PutBackMark {
            kept_folder: PathBuf::from(text_column(row, 6, FilesystemPath::new)?.as_str()),
            target_folder: PathBuf::from(target_folder.as_str()),
            record_folder: PathBuf::from(record_folder.as_str()),
            new_branch: restoring_branch,
        }),
        // The table's checks set both or neither.
        (Some(_), None) | (None, _) => None,
    };
    let size_bytes = match row.get_ref(13)? {
        ValueRef::Null => None,
        ValueRef::Integer(_) | ValueRef::Real(_) | ValueRef::Text(_) | ValueRef::Blob(_) => {
            Some(safe_int_column(row, 13)?)
        }
    };
    Ok(RemovedWorktreeRow {
        removed_worktree_id: text_column(row, 0, |text| RemovedWorktreeId::new(&text))?,
        mount_id: text_column(row, 1, |text| RepoMountId::new(&text))?,
        project_id: text_column(row, 2, |text| ProjectId::new(&text))?,
        created_by_session_id: text_column(row, 3, |text| SessionId::new(&text))?,
        worktree_name: text_column(row, 4, FreeFormText::new)?,
        original_path: text_column(row, 5, FilesystemPath::new)?,
        kept_path: text_column(row, 6, FilesystemPath::new)?,
        branch: text_column(row, 7, GitRefName::new)?,
        is_on_branch: row.get(8)?,
        base_ref: text_column(row, 9, GitRefName::new)?,
        head_commit: text_column(row, 10, |text| {
            GitObjectId::new(text).ok_or(StoredObjectIdInvalid)
        })?,
        record_folder: text_column(row, 11, FilesystemPath::new)?,
        removed_at: text_column(row, 12, WireInstant::try_from)?,
        size_bytes,
        size_read_at: optional_text_column(row, 14, WireInstant::try_from)?,
        restored_worktree_id: optional_text_column(row, 15, |text| WorktreeId::new(&text))?,
        put_back_mark,
        place: place_column(row, 20)?,
        original_worktree_id: text_column(row, 21, |text| WorktreeId::new(&text))?,
    })
}

fn mount_of(row: &Row<'_>) -> rusqlite::Result<KeptCopyMount> {
    Ok(KeptCopyMount {
        id: text_column(row, 0, |text| RepoMountId::new(&text))?,
        canonical_root: text_column(row, 1, FilesystemPath::new)?,
        common_folder: row.get::<_, Option<String>>(2)?.map(PathBuf::from),
        place: place_column(row, 3)?,
    })
}

// A stored commit that is no git object name.
#[derive(Debug, thiserror::Error)]
#[error("the stored commit is no git object name")]
struct StoredObjectIdInvalid;
