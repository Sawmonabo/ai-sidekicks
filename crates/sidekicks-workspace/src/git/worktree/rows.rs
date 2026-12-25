//! The `worktrees` rows the worktree modules read back and the statements more than one of them
//! writes, the conditions that say a row is live, that it stands ready to work in and that a run
//! works in a tree, the join to a tree's newest branch context, and what a refused compare-and-swap
//! on one of its transitions means.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::LazyLock;

use rusqlite::Connection;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidText;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::worktree::lifecycle::{WorktreeId, WorktreeState};
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};
use sidekicks_store::database::writer::WriteError;
use strum::VariantArray;

use crate::folder::canonical_path::folder_key;
use crate::git::process::GitRunner;
use crate::git::worktree::schema::BRANCH_RELEASING_STATE_LIST;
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
    /// Its state.
    pub(crate) state: WorktreeState,
}

/// An `attached` repo mount, the only kind a worktree is made from, and its project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttachedMountRow {
    /// `repo_mounts.id`.
    pub(crate) id: RepoMountId,
    /// The repository's root folder.
    pub(crate) canonical_root: FilesystemPath,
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
    /// git's id for the tree git made there; `None` for a folder git reads as no linked tree.
    pub(crate) git_worktree_id: Option<String>,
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

/// The SQL condition that the `worktrees` row read as `table` stands ready to work in: live and
/// made, so a tree still being made is left out.
pub(crate) fn standing_worktree_state_predicate(table: &str) -> String {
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

/// `creating -> ready`, the one transition both a new tree and a put-back tree take.
pub(crate) static MARK_READY_SQL: LazyLock<String> = LazyLock::new(|| {
    let ready = <&'static str>::from(WorktreeState::Ready);
    let creating = <&'static str>::from(WorktreeState::Creating);
    format!(
        "UPDATE worktrees
    SET state = '{ready}', updated_at = @now
  WHERE id = @worktree_id AND state = '{creating}'"
    )
});

// `state` is left to the column DEFAULT ('creating'); naming it would copy that fact.
const INSERT_WORKTREE_SQL: &str = "INSERT INTO worktrees (
    id, repo_mount_id, created_by_session_id, created_by_run_id,
    branch_name, base_ref, fs_root, git_worktree_id, created_at, updated_at
  ) VALUES (
    @id, @repo_mount_id, @created_by_session_id, @created_by_run_id,
    @branch_name, @base_ref, @fs_root, @git_worktree_id, @now, @now
  )";

/// The `creating` row's insert, for a write that also appends its `worktree.created`.
pub(crate) fn insert_worktree_statement(row: &NewWorktreeRow) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(INSERT_WORKTREE_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@id", row.id.text().as_str()),
            text_binding("@repo_mount_id", row.repo_mount_id.text().as_str()),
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
            nullable_text_binding("@git_worktree_id", row.git_worktree_id.as_deref()),
            text_binding("@now", row.now.as_str()),
        ]),
        expected_row_count: None,
    }
}

// `creating` at one name -> `creating` at the next a creation's name walk tries, for a row git has
// made no tree for yet.
static MOVE_CREATING_ROW_SQL: LazyLock<String> = LazyLock::new(|| {
    let creating = <&'static str>::from(WorktreeState::Creating);
    format!(
        "UPDATE worktrees
    SET branch_name = @branch_name, fs_root = @fs_root, updated_at = @now
  WHERE id = @worktree_id AND state = '{creating}' AND git_worktree_id IS NULL"
    )
});

/// Moves the `creating` row `worktree_id` to the next name its walk tries, `branch_name` at
/// `fs_root`, before git runs at that name. The write is refused unless it changes that one row,
/// and by the active-branch index while a live tree holds `branch_name`.
pub(crate) fn move_creating_row_statement(
    worktree_id: &WorktreeId,
    branch_name: &GitRefName,
    fs_root: &FilesystemPath,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(MOVE_CREATING_ROW_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@worktree_id", worktree_id.text().as_str()),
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

const STAMP_GIT_WORKTREE_ID_SQL: &str = "UPDATE worktrees
    SET git_worktree_id = @git_worktree_id, updated_at = @now
  WHERE id = @worktree_id";

/// Stamps `git_worktree_id`, git's id for the tree now at the worktree row `worktree_id`'s folder,
/// on that row: a rebuilt tree's new record, or the record of a tree bound as it stands again. The
/// write is refused unless it changes that one row.
pub(crate) fn stamp_git_worktree_id_statement(
    worktree_id: &WorktreeId,
    git_worktree_id: Option<&str>,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(STAMP_GIT_WORKTREE_ID_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@worktree_id", worktree_id.text().as_str()),
            nullable_text_binding("@git_worktree_id", git_worktree_id),
            text_binding("@now", WireInstant::now().as_str()),
        ]),
        expected_row_count: Some(1),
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
pub(crate) const UNRELEASED_RUN_IN_WORKTREE_SQL: &str = "SELECT run.session_id
    FROM worktrees
    JOIN repo_mounts AS tree_mount ON tree_mount.id = worktrees.repo_mount_id
    JOIN run_execution_contexts AS run
      ON run.worktree_id = worktrees.id
      OR run.execution_root = worktrees.fs_root
      OR substr(run.execution_root, 1, length(worktrees.fs_root) + 1)
         IN (worktrees.fs_root || '/', worktrees.fs_root || '\\')
    JOIN workspaces AS workspace ON workspace.id = run.workspace_id
    JOIN repo_mounts AS running_mount ON running_mount.id = workspace.repo_mount_id
   WHERE worktrees.id = @worktree_id
     AND tree_mount.place IS running_mount.place
     AND run.released_at IS NULL
   ORDER BY run.created_at ASC
   LIMIT 1";

/// The statements [`read_unreleased_runs`] prepares on a pooled connection: every run context
/// whose run has not ended.
pub const UNRELEASED_RUNS_STATEMENT_CAPACITY: usize = 1;

// Every run context whose run has not ended, oldest first, for a resolved-path comparison; its
// columns are `UnreleasedRunRow`'s, in order.
const UNRELEASED_RUNS_SQL: &str =
    "SELECT run.session_id, run.workspace_id, run.worktree_id, run.execution_root,mount.place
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
