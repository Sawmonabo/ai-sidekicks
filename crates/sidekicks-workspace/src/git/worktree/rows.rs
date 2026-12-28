//! The `worktrees` rows the worktree modules read back and the statements more than one of them
//! writes, the conditions that say a row is live, that it stands ready to work in and that a run
//! works in a tree, the join to a tree's newest branch context, and what a refused compare-and-swap
//! on one of its transitions means.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, WorkspaceId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, place_value, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::database::writer::WriteError;
use strum::VariantArray;

use crate::folder::canonical_path::folder_key;
use crate::git::process::GitRunner;
use crate::git::worktree::schema::BRANCH_RELEASING_STATE_LIST;
use crate::git::worktree::tree_records::ownership::TreeRegistration;
use crate::row_guards::COMMON_DIR_METADATA_PATH;
use crate::trust_envelope::is_contained_within;

/// The `worktrees` columns a removal reads: the row, its mount, creator, folder, branch and state,
/// each parsed to its type where the row is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeRow {
    /// `worktrees.id`.
    pub(crate) id: WorktreeId,
    /// The mount the tree belongs to.
    pub(crate) repo_mount_id: RepoMountId,
    /// The session that made it.
    pub(crate) created_by_session_id: SessionId,
    /// Its branch.
    pub(crate) branch_name: GitRefName,
    /// The base its branch was cut from, as given.
    pub(crate) base_ref: GitRefName,
    /// The tree's folder.
    pub(crate) fs_root: FilesystemPath,
    /// The mounted project's place when this row was read.
    pub(crate) place: Option<Place>,
    /// The disk proof captured when the tree was registered.
    pub(crate) registration: Option<TreeRegistration>,
    /// Its state.
    pub(crate) state: WorktreeState,
}

/// An `attached` repo mount, the only kind a worktree is made from, and its project.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AttachedMountRow {
    /// `repo_mounts.id`.
    pub(crate) id: RepoMountId,
    /// The repository's root folder.
    pub(crate) canonical_root: FilesystemPath,
    /// The resolved Git common folder recorded at attach, absent on a plain project.
    pub(crate) common: Option<PathBuf>,
    /// The project the mount belongs to.
    pub(crate) project_id: ProjectId,
    /// Where the repository is, for its git calls; absent on macOS and Linux.
    pub(crate) place: Option<Place>,
}

/// One run context whose run has not ended, as [`read_unreleased_runs`] reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreleasedRunRow {
    /// The disk of the run's workspace.
    place: Option<Place>,
    /// The session the run belongs to.
    pub(crate) session_id: SessionId,
    /// The workspace the run is bound in: its session's own, or a workflow run's own.
    pub workspace_id: WorkspaceId,
    /// The tree the run works in; `None` for a run in the mount's own checkout.
    pub(crate) worktree_id: Option<WorktreeId>,
    /// The folder the run works in, as recorded.
    pub(crate) execution_root: FilesystemPath,
}

impl UnreleasedRunRow {
    /// Whether the run works in the tree `worktree_id`, whose folder `folder_key`
    /// resolved to `tree_key`: its context names the tree, or its root resolved is the tree's
    /// folder or inside it. The one test a tree's removal refuses on and its sweep passes over a
    /// session for. Fails when the run's root cannot be resolved.
    pub async fn is_in_tree(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        worktree_id: WorktreeId,
        tree_key: &Path,
    ) -> io::Result<bool> {
        if self.worktree_id == Some(worktree_id) {
            return Ok(true);
        }
        if self.place.as_ref() != place {
            return Ok(false);
        }
        let root_key = folder_key(git, place, Path::new(self.execution_root.as_str())).await?;
        Ok(is_contained_within(&root_key, tree_key))
    }
}

/// The values of a `creating` row's insert.
#[derive(Clone, Debug)]
pub(crate) struct NewWorktreeRow {
    /// The new tree.
    pub(crate) id: WorktreeId,
    /// The mount it is made on.
    pub(crate) repo_mount_id: RepoMountId,
    /// The session that makes it.
    pub(crate) created_by_session_id: SessionId,
    /// The run that makes it; `None` for a prepare before any run.
    pub(crate) created_by_run_id: Option<RunId>,
    /// Its branch.
    pub(crate) branch_name: GitRefName,
    /// The base its branch is cut from, as given.
    pub(crate) base_ref: GitRefName,
    /// The tree's folder.
    pub(crate) fs_root: FilesystemPath,
    /// The registration of a put-back. Absent until Git completes an ordinary add.
    pub(crate) registration: Option<TreeRegistration>,
    /// When it is made, written as both its creation and its last change.
    pub(crate) now: WireInstant,
}

/// The SQL condition that the `worktrees` row read as `table` is live, on disk and holding its
/// branch; built from the same state list as `idx_worktrees_active_branch`, so live reads agree
/// with it.
pub fn live_worktree_state_predicate(table: &str) -> String {
    format!(
        "{table}.state NOT IN ({})",
        BRANCH_RELEASING_STATE_LIST.as_str()
    )
}

/// [`live_worktree_state_predicate`] for a query that reads the table by its own name.
pub(crate) static LIVE_WORKTREE_STATE_PREDICATE: LazyLock<String> =
    LazyLock::new(|| live_worktree_state_predicate("worktrees"));

/// A tree available to use. During a repository move, only the move
/// itself can use a row that still owns an outstanding pointer write.
pub(crate) fn standing_worktree_state_predicate(table: &str) -> String {
    format!(
        "({} AND {table}.pending_link IS NULL)",
        made_worktree_state_predicate(table)
    )
}

/// The lifecycle states eligible for a move, including one already in progress.
pub(crate) fn made_worktree_state_predicate(table: &str) -> String {
    let standing = sql_list_of(
        WorktreeState::VARIANTS
            .iter()
            .copied()
            .filter(|&state| is_standing(state))
            .map(<&'static str>::from),
    );
    format!("{table}.state IN ({standing})")
}

/// A made tree on disk that a run or a move may use.
pub(crate) fn is_standing(state: WorktreeState) -> bool {
    match state {
        WorktreeState::Ready | WorktreeState::Dirty | WorktreeState::Merged => true,
        WorktreeState::Creating | WorktreeState::Retired | WorktreeState::Failed => false,
    }
}

/// The join that reads, as `newest`, the newest branch context recorded for the tree read as
/// `table`, whose `base_branch` stands before the tree's own `base_ref` where one was recorded.
pub(crate) fn newest_branch_context_join(table: &str) -> String {
    format!(
        "LEFT JOIN branch_contexts AS newest
     ON newest.id = (SELECT context.id FROM branch_contexts AS context
                      WHERE context.worktree_id = {table}.id
                      ORDER BY context.updated_at DESC, context.id DESC
                      LIMIT 1)"
    )
}

/// A put-back becomes ready in the same transaction that inserts its registration.
pub(crate) static MARK_READY_SQL: LazyLock<String> = LazyLock::new(|| {
    let ready = <&'static str>::from(WorktreeState::Ready);
    let creating = <&'static str>::from(WorktreeState::Creating);
    format!(
        "UPDATE worktrees
    SET state = '{ready}', updated_at = @now
  WHERE id = @worktree_id AND state = '{creating}' AND git_registration IS NOT NULL"
    )
});

// `state` is left to the column DEFAULT ('creating'); naming it would copy that fact.
static INSERT_WORKTREE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO worktrees (
    id, repo_mount_id, created_by_session_id, created_by_run_id,
    branch_name, base_ref, fs_root, git_registration, created_at, updated_at
  )
  SELECT @id, id, @created_by_session_id, @created_by_run_id,
         @branch_name, @base_ref, @fs_root, @git_registration, @now, @now
    FROM repo_mounts
   WHERE id = @repo_mount_id AND state = @attached
     AND (@git_registration IS NOT NULL OR {})",
        available_add_folder(),
    )
});

/// The `creating` row's insert, for a write that also appends its `worktree.created`.
pub(crate) fn insert_worktree_statement(row: &NewWorktreeRow) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_WORKTREE_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", row.id.text().as_str()),
            text_binding("@repo_mount_id", row.repo_mount_id.text().as_str()),
            text_binding("@attached", <&'static str>::from(RepoMountState::Attached)),
            text_binding(
                "@created_by_session_id",
                row.created_by_session_id.text().as_str(),
            ),
            nullable_text_binding(
                "@created_by_run_id",
                row.created_by_run_id
                    .map(|run_id| run_id.text())
                    .as_ref()
                    .map(UuidText::as_str),
            ),
            text_binding("@branch_name", row.branch_name.as_str()),
            text_binding("@base_ref", row.base_ref.as_str()),
            text_binding("@fs_root", row.fs_root.as_str()),
            nullable_text_binding(
                "@git_registration",
                row.registration
                    .as_ref()
                    .map(TreeRegistration::text)
                    .as_deref(),
            ),
            text_binding("@now", row.now.as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

// `creating` at one name -> `creating` at the next a creation's name walk tries, for a row git has
// made no tree for yet.
static MOVE_CREATING_ROW_SQL: LazyLock<String> = LazyLock::new(|| {
    let creating = <&'static str>::from(WorktreeState::Creating);
    format!(
        "UPDATE worktrees
    SET branch_name = @branch_name, fs_root = @fs_root, updated_at = @now
  WHERE id = @worktree_id AND state = '{creating}' AND git_registration IS NULL
    AND repo_mount_id = @repo_mount_id AND {}",
        available_add_folder(),
    )
});

/// Moves the `creating` row `worktree_id` to the next name its walk tries, `branch_name` at
/// `fs_root`, before git runs at that name. The write is refused unless it changes that one row,
/// and by the active-branch index while a live tree holds `branch_name`.
pub(crate) fn move_creating_row_statement(
    repo_mount_id: RepoMountId,
    worktree_id: &WorktreeId,
    branch_name: &GitRefName,
    fs_root: &FilesystemPath,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(MOVE_CREATING_ROW_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@worktree_id", worktree_id.text().as_str()),
            text_binding("@repo_mount_id", repo_mount_id.text().as_str()),
            text_binding("@branch_name", branch_name.as_str()),
            text_binding("@fs_root", fs_root.as_str()),
            text_binding("@now", WireInstant::now().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

/// Whether `failure` is a unique index's refusal of a statement, the active-branch index's among
/// them.
pub(crate) fn is_unique_refusal(failure: &WriteError) -> bool {
    failure.failed_statement().is_some_and(|(_index, error)| {
        error.sqlite_extended_error_code() == Some(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE)
    })
}

/// The immutable starting commit and whether this add owns the new branch.
/// A reused branch is never eligible for deletion.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CreationBase {
    /// The selected commit, resolved before Git started the add.
    pub(crate) commit: GitObjectId,
    /// True only for a branch created by this add.
    pub(crate) created_branch: bool,
    /// A durable session transfer owns this reservation across restarts.
    pub(crate) transfer: bool,
}

static CREATION_GUARD: LazyLock<String> = LazyLock::new(|| {
    format!(
        "id = @worktree_id AND fs_root = @folder AND repo_mount_id = @mount_id
     AND state = '{}' AND EXISTS (
         SELECT 1 FROM repo_mounts AS mount WHERE mount.id = @mount_id
           AND mount.state = '{}' AND mount.canonical_root = @repository
           AND mount.place IS @place AND json_extract(mount.metadata, @common_path) = @common
     )",
        <&'static str>::from(WorktreeState::Creating),
        <&'static str>::from(RepoMountState::Attached),
    )
});

static REGISTER_CREATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees SET git_registration = @registration, creation_base = @base,
            updated_at = @now WHERE {} AND git_registration IS NULL",
        CREATION_GUARD.as_str()
    )
});

static BIND_CREATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees SET state = '{}', updated_at = @now
         WHERE {} AND git_registration = @registration AND creation_base IS @base",
        <&'static str>::from(WorktreeState::Ready),
        CREATION_GUARD.as_str()
    )
});

// Keep the creating reservation through rollback, including any waits on Git.
static CHECK_ROLLBACK_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees SET updated_at = @now
          WHERE {} AND git_registration = @registration AND creation_base = @base
            AND NOT EXISTS ({})",
        CREATION_GUARD.as_str(),
        UNRELEASED_RUN_IN_WORKTREE_SQL.as_str(),
    )
});

static FAIL_CREATION_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE worktrees SET state = '{}', updated_at = @now
         WHERE {} AND git_registration = @registration AND creation_base IS @base",
        <&'static str>::from(WorktreeState::Failed),
        CREATION_GUARD.as_str()
    )
});

/// The transitions of a newly added tree. All writes require the same attached
/// mount and occupied row. Only the first can establish the registration.
pub(crate) enum CreationWrite {
    /// Register Git's completed add.
    Register,
    /// Bind the registered tree with its creation event.
    Bind,
    /// Authorize rollback while retaining exclusive use of the checkout.
    Rollback,
    /// Release the failed add after rollback has settled.
    Fail,
}

impl CreationWrite {
    /// The guarded write for the verified checkout and original branch base.
    pub(crate) fn statement(
        self,
        worktree_id: &WorktreeId,
        mount: &AttachedMountRow,
        folder: &Path,
        registration: &TreeRegistration,
        base: &CreationBase,
    ) -> WriteStatement {
        let sql = match self {
            Self::Register => REGISTER_CREATION_SQL.as_str(),
            Self::Bind => BIND_CREATION_SQL.as_str(),
            Self::Rollback => CHECK_ROLLBACK_SQL.as_str(),
            Self::Fail => FAIL_CREATION_SQL.as_str(),
        };
        WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@worktree_id", worktree_id.text().as_str()),
                text_binding("@mount_id", mount.id.text().as_str()),
                text_binding("@folder", &folder.to_string_lossy()),
                text_binding("@repository", mount.canonical_root.as_str()),
                (Cow::Borrowed("@place"), place_value(mount.place.as_ref())),
                text_binding("@common_path", COMMON_DIR_METADATA_PATH),
                nullable_text_binding(
                    "@common",
                    mount
                        .common
                        .as_ref()
                        .map(|path| path.to_string_lossy())
                        .as_deref(),
                ),
                text_binding("@registration", &registration.text()),
                text_binding(
                    "@base",
                    &serde_json::to_string(base)
                        .expect("the branch creation base is a commit and a flag"),
                ),
                text_binding("@now", WireInstant::now().as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }
}

/// A transition statement `sql` on the worktree row `worktree_id`, binding `@worktree_id` and
/// `@now`; the write is refused unless it changes `expected_row_count` rows, when one is given.
pub(crate) fn transition_statement(
    sql: &'static str,
    worktree_id: &WorktreeId,
    now: &WireInstant,
    expected_row_count: Option<usize>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![
            text_binding("@worktree_id", worktree_id.text().as_str()),
            text_binding("@now", now.as_str()),
        ]),
        expected_row_count,
    }
}

/// The run contexts of the worktree `@worktree_id` whose run has not ended, matched as stored: a
/// run works in the tree when its context names the tree or roots at its folder or below it,
/// under either platform's separator. The retirement's write checks this inside its transaction;
/// a run recorded under another spelling of the folder is caught before the write by the
/// resolved-path test over [`read_unreleased_runs`].
pub(crate) static UNRELEASED_RUN_IN_WORKTREE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run.session_id
    FROM worktrees
    JOIN repo_mounts AS tree_mount ON tree_mount.id = worktrees.repo_mount_id
    JOIN run_execution_contexts AS run ON coalesce(run.worktree_id, run.bound_worktree_id) = worktrees.id OR {inside}
    JOIN workspaces AS workspace ON workspace.id = run.workspace_id
    JOIN repo_mounts AS running_mount ON running_mount.id = workspace.repo_mount_id
   WHERE worktrees.id = @worktree_id
     AND tree_mount.place IS running_mount.place
     AND run.released_at IS NULL
   ORDER BY run.created_at ASC
   LIMIT 1",
        inside = execution_inside_tree("run.execution_root", "worktrees.fs_root", "tree_mount.place"),
    )
});

// The same exclusion applies across mounts in one place, even for a bound
// workspace with no worktree id, and covers the hidden slot during a rebuild.
static RESERVED_TREE_ROOTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT slot.root, owner.place, slot.moving FROM (
           SELECT repo_mount_id AS mount, fs_root AS root, NULL AS moving FROM worktrees
            WHERE state = '{creating}' OR pending_rebuild IS NOT NULL OR pending_link IS NOT NULL
               OR (state = '{retired}' AND cleaned_at IS NULL)
           UNION ALL
           SELECT repo_mount_id, json_extract(pending_link, '$.checkout_move'), id FROM worktrees
            WHERE json_extract(pending_link, '$.checkout_move') IS NOT NULL
           UNION ALL
           SELECT repo_mount_id, json_extract(pending_rebuild, '$.beside'), NULL FROM worktrees
            WHERE pending_rebuild IS NOT NULL
           UNION ALL
           SELECT mount_id, original_path, NULL FROM removed_worktrees WHERE removed_at IS NULL
           UNION ALL
           SELECT mount_id, restoring_to, NULL FROM removed_worktrees WHERE restoring_to IS NOT NULL
         ) AS slot JOIN repo_mounts AS owner ON owner.id = slot.mount
         WHERE owner.place IS (SELECT place FROM repo_mounts WHERE id = @repo_mount_id)",
        creating = <&'static str>::from(WorktreeState::Creating),
        retired = <&'static str>::from(WorktreeState::Retired),
    )
});

/// Reads the occupied creation, rebuild, put-back and retirement slots in
/// this mount's place. Fails if the reservations cannot be read.
pub(crate) fn reserved_tree_roots(
    connection: &Connection,
    mount: RepoMountId,
) -> rusqlite::Result<Vec<PathBuf>> {
    connection
        .prepare_cached(&RESERVED_TREE_ROOTS_SQL)?
        .query_map([mount.text().as_str()], |row| {
            row.get::<_, String>(0).map(PathBuf::from)
        })?
        .collect()
}

/// A new checkout cannot reuse a path still reserved for cleanup or recovery.
/// A put-back already owns its slot when it inserts the completed registration.
pub(super) fn available_add_folder() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM ({}) AS reserved WHERE reserved.root = @fs_root)",
        RESERVED_TREE_ROOTS_SQL.as_str(),
    )
}

/// Admission inside a write for the same place and the execution root or its
/// checkout. The caller binds `@repo_mount_id` and `@checkout_root`.
pub(crate) fn outside_reserved_trees(root: &str) -> String {
    outside_reservations(root, "1")
}

/// Only the checkout moving to its reserved destination may finish there.
pub(super) fn available_move_target() -> String {
    format!(
        "{} AND NOT EXISTS (
            SELECT 1 FROM worktrees AS other
            JOIN repo_mounts AS host ON host.id = other.repo_mount_id
            WHERE other.id <> @worktree_id AND other.fs_root = @checkout_root AND {}
              AND host.place IS (SELECT place FROM repo_mounts WHERE id = @repo_mount_id))",
        outside_reservations("@checkout_root", "blocked.moving IS NOT @worktree_id"),
        live_worktree_state_predicate("other"),
    )
}

fn outside_reservations(root: &str, include: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM ({}) AS blocked
                     WHERE {include} AND (blocked.root = @checkout_root OR {}))",
        RESERVED_TREE_ROOTS_SQL.as_str(),
        execution_inside_tree(root, "blocked.root", "blocked.place"),
    )
}

/// Matches the stored root itself and component descendants. Use for both
/// reservations so a nested checkout cannot start its run during a removal.
pub(crate) fn execution_inside_tree(root: &str, tree: &str, place: &str) -> String {
    // Backslash is a filename character on Linux, including inside WSL.
    let prefix = format!("substr({root}, 1, length({tree}) + 1)");
    format!(
        "({root} = {tree} OR {prefix} = {tree} || '/'
          OR ({place} = '\"windows\"' AND {prefix} = {tree} || '\\'))"
    )
}

/// The statements [`read_unreleased_runs`] prepares on a pooled connection: every run context
/// whose run has not ended.
pub const UNRELEASED_RUNS_STATEMENT_CAPACITY: usize = 1;

// Every run context whose run has not ended, oldest first, for a resolved-path comparison; its
// columns are `UnreleasedRunRow`'s, in order.
const UNRELEASED_RUNS_SQL: &str =
    "SELECT run.session_id, run.workspace_id, coalesce(run.worktree_id, run.bound_worktree_id),
           run.execution_root, mount.place
    FROM run_execution_contexts AS run
    JOIN workspaces AS workspace ON workspace.id = run.workspace_id
    JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
   WHERE run.released_at IS NULL
   ORDER BY run.created_at ASC, run.run_id ASC";

/// Every run context whose run has not ended, oldest first, each tested against a tree with
/// [`UnreleasedRunRow::is_in_tree`]. Fails when the rows cannot be read.
pub fn read_unreleased_runs(connection: &Connection) -> rusqlite::Result<Vec<UnreleasedRunRow>> {
    connection
        .prepare_cached(UNRELEASED_RUNS_SQL)?
        .query_map([], |row| {
            Ok(UnreleasedRunRow {
                place: sidekicks_store::database::stored_column::place_column(row, 4)?,
                session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                workspace_id: text_column(row, 1, |text| WorkspaceId::new(&text))?,
                worktree_id: optional_text_column(row, 2, |text| WorktreeId::new(&text))?,
                execution_root: text_column(row, 3, FilesystemPath::new)?,
            })
        })?
        .collect()
}

/// The worktree row changes whose compare-and-swap a refusal names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorktreeRowChange {
    /// The retirement's write.
    Retire,
    /// `creating -> ready`.
    MarkReady,
}

// The change in words, as a refusal names it.
impl fmt::Display for WorktreeRowChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Retire => "retire",
            Self::MarkReady => "mark ready",
        })
    }
}

/// A refused compare-and-swap on one worktree row: the row left its expected state before the
/// write committed. An internal consistency failure with no caller repair.
#[derive(Debug, thiserror::Error)]
#[error(
    "cannot {change} worktree \"{worktree_id}\": it left its expected state before the write \
     committed"
)]
pub struct WorktreeRowRefusal {
    /// The worktree whose row moved.
    pub(crate) worktree_id: WorktreeId,
    /// The change that was refused.
    pub(crate) change: WorktreeRowChange,
    /// The writer's refusal.
    #[source]
    pub(crate) write: WriteError,
}

impl WorktreeRowRefusal {
    /// What `failure` means for the `change` of `worktree_id`'s row: the refusal when the writer
    /// refused the write, else `failure` unchanged as the error.
    pub(crate) fn explain(
        failure: WriteError,
        worktree_id: WorktreeId,
        change: WorktreeRowChange,
    ) -> Result<Self, WriteError> {
        if !matches!(failure, WriteError::Refused { .. }) {
            return Err(failure);
        }
        Ok(Self {
            worktree_id,
            change,
            write: failure,
        })
    }
}
