//! The worktree rows that run rows point at, for tests that keep foreign keys on: the workspace
//! rows, a live worktree on their mount and that worktree's branch context, and a run's execution
//! context on it.

#[cfg(test)]
use std::path::Path;

#[cfg(test)]
use rusqlite::params;
use rusqlite::{Connection, named_params};
#[cfg(test)]
use sidekicks_contracts::repo::mount::{ExecutionMode, WorkspaceState};
#[cfg(test)]
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::worktree::lifecycle::WorktreeState;

#[cfg(test)]
use crate::git::worktree::schema::WORKTREE_SCHEMA_SQL;
#[cfg(test)]
use crate::test_rows::create_workspace_tables;
use crate::test_rows::{PARENT_ROWS_AT, WORKSPACE_MOUNT_ID, insert_workspace_rows};

/// The live worktree the parent branch context names.
pub(crate) const PARENT_WORKTREE_ID: &str = "parent-worktree";

/// Creates the workspace and worktree tables the rows sit in. Fails as SQLite does.
#[cfg(test)]
pub(crate) fn create_worktree_tables(connection: &Connection) -> rusqlite::Result<()> {
    create_workspace_tables(connection)?;
    connection.execute_batch(&WORKTREE_SCHEMA_SQL)
}

/// Stores the workspace rows, the worktree [`PARENT_WORKTREE_ID`] on their mount and its branch
/// context `branch-context` in workspace `workspace`.
pub fn insert_worktree_rows(connection: &Connection) {
    insert_workspace_rows(connection);
    let ready = <&'static str>::from(WorktreeState::Ready);
    let rows = [
        worktree_row(PARENT_WORKTREE_ID, "parent", ready),
        format!(
            "INSERT INTO branch_contexts (id, workspace_id, worktree_id, base_branch, \
             head_branch, created_at, updated_at) VALUES ('branch-context', 'workspace', \
             '{PARENT_WORKTREE_ID}', 'main', 'parent', '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}')"
        ),
    ];
    for row in rows {
        connection
            .execute_batch(&row)
            .expect("a worktree row is admitted");
    }
}

/// The insert of worktree `id` on the workspace rows' mount, on `branch_name`, at the state text
/// `state`.
pub(crate) fn worktree_row(id: &str, branch_name: &str, state: &str) -> String {
    format!(
        "INSERT INTO worktrees (id, repo_mount_id, created_by_session_id, branch_name, base_ref, \
         fs_root, state, created_at, updated_at) VALUES ('{id}', '{WORKSPACE_MOUNT_ID}', \
         'session', '{branch_name}', 'main', '/worktrees/{id}', '{state}', '{PARENT_ROWS_AT}', \
         '{PARENT_ROWS_AT}')"
    )
}

/// A run's execution context row on the parent branch context in workspace `workspace`, made at
/// [`PARENT_ROWS_AT`]; [`RunContextRow::BOUND_ROOT`] fills the fields a test leaves alone.
#[derive(Clone, Copy, Debug)]
pub struct RunContextRow<'a> {
    /// The run.
    pub run_id: &'a str,
    /// The session the run belongs to.
    pub session_id: &'a str,
    /// The mode's text, any text, so a test can store one outside the set.
    pub execution_mode: &'a str,
    /// Where the run executes.
    pub execution_root: &'a str,
    /// The checkout's top level.
    pub checkout_root: Option<&'a str>,
    /// The repository's common git folder.
    pub git_common_dir: Option<&'a str>,
    /// Observation for an actual checkout. Rows naming synthetic paths lack readable evidence.
    pub checkout_identity: &'a str,
    /// The worktree the run executes in.
    pub worktree_id: Option<&'a str>,
    /// When the run let its context go.
    pub released_at: Option<&'a str>,
}

impl RunContextRow<'_> {
    /// The unreleased bound-root run `run` in the checkout `/repos/app`.
    pub const BOUND_ROOT: RunContextRow<'static> = RunContextRow {
        run_id: "run",
        session_id: "session",
        execution_mode: "boundRoot",
        execution_root: "/repos/app",
        checkout_root: Some("/repos/app"),
        git_common_dir: Some("/repos/app/.git"),
        checkout_identity: "{}",
        worktree_id: None,
        released_at: None,
    };

    /// Stores the row. Fails as SQLite does, a constraint's refusal among them.
    pub fn insert(&self, connection: &Connection) -> rusqlite::Result<()> {
        connection
            .execute(
                "INSERT INTO run_execution_contexts (run_id, session_id, workspace_id, \
                 execution_mode, execution_root, checkout_root, git_common_dir, worktree_id, \
                 checkout_identity, branch_context_id, created_at, released_at) \
                 VALUES (:run_id, :session_id, \
                 'workspace', :execution_mode, :execution_root, :checkout_root, :git_common_dir, \
                 :worktree_id, :identity, 'branch-context', :created_at, :released_at)",
                named_params! {
                    ":run_id": self.run_id,
                    ":session_id": self.session_id,
                    ":execution_mode": self.execution_mode,
                    ":execution_root": self.execution_root,
                    ":checkout_root": self.checkout_root,
                    ":git_common_dir": self.git_common_dir,
                    ":identity": self.checkout_identity,
                    ":worktree_id": self.worktree_id,
                    ":created_at": PARENT_ROWS_AT,
                    ":released_at": self.released_at,
                },
            )
            .map(drop)
    }
}

/// Stores an unreleased run whose root is inside `tree` and names no tree, so only the
/// resolved-path comparison finds it there, its workspace standing at `repository`; answers the
/// run's id. Panics when a row cannot be stored.
#[cfg(test)]
pub(crate) fn store_run_inside(
    connection: &Connection,
    mount: &str,
    repository: &Path,
    tree: &Path,
) -> String {
    let workspace_id = mint_uuid_v7().to_string();
    let branch_context_id = mint_uuid_v7().to_string();
    let run_id = mint_uuid_v7().to_string();
    connection
        .execute(
            "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, fs_root, \
             state, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                workspace_id,
                mint_uuid_v7().to_string(),
                mount,
                <&'static str>::from(ExecutionMode::BoundRoot),
                repository.to_string_lossy(),
                <&'static str>::from(WorkspaceState::Ready),
                PARENT_ROWS_AT,
            ],
        )
        .expect("the workspace is stored");
    connection
        .execute(
            "INSERT INTO branch_contexts (id, workspace_id, base_branch, head_branch, \
             created_at, updated_at) VALUES (?1, ?2, 'main', 'main', ?3, ?3)",
            params![branch_context_id, workspace_id, PARENT_ROWS_AT],
        )
        .expect("the branch context is stored");
    connection
        .execute(
            "INSERT INTO run_execution_contexts (run_id, session_id, workspace_id, \
             execution_mode, execution_root, checkout_root, git_common_dir, \
             checkout_identity, branch_context_id, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, json_object(), ?8, ?9)",
            params![
                run_id,
                mint_uuid_v7().to_string(),
                workspace_id,
                <&'static str>::from(ExecutionMode::BoundRoot),
                tree.join("nested").to_string_lossy(),
                tree.to_string_lossy(),
                repository.join(".git").to_string_lossy(),
                branch_context_id,
                PARENT_ROWS_AT,
            ],
        )
        .expect("the run is stored");
    run_id
}
