//! The worktrees, removed worktrees, branch contexts and run execution contexts tables, which the
//! daemon's schema runs with the rest, after the workspace tables they reference. Every closed set
//! a column holds is written from its enum.

use std::sync::LazyLock;

use sidekicks_contracts::repo::mount::ExecutionMode;
use sidekicks_contracts::worktree::lifecycle::WorktreeState;
use sidekicks_store::database::schema::{SchemaPart, SchemaParts};
use sidekicks_store::database::sql_list::{sql_list_of, sql_list_of_every};
use strum::VariantArray;

/// The worktree part of the daemon's schema: worktrees, the kept copies of removed ones, branch
/// contexts and each run's execution context, in foreign-key order.
pub(crate) static WORKTREE_SCHEMA_SQL: LazyLock<String> = LazyLock::new(worktree_schema_sql);

/// The worktree states that release their branch, as a SQL list: a tree in any other state is live
/// and holds its branch. The partial unique index and every live-tree read take this one text, so
/// SQLite can use the index for them.
pub(crate) static BRANCH_RELEASING_STATE_LIST: LazyLock<String> = LazyLock::new(|| {
    sql_list_of(
        WorktreeState::VARIANTS
            .iter()
            .copied()
            .filter(|&state| !is_holding_its_branch(state))
            .map(<&'static str>::from),
    )
});

/// The workspace's list and the worktree part.
pub fn schema_parts() -> SchemaParts {
    crate::schema::schema_parts()
        .with_part(SchemaPart::new("worktree", WORKTREE_SCHEMA_SQL.as_str()))
}

// Git's own rule: a checkout on disk holds its branch, so a tree in any state but these two keeps
// another from being made on it.
fn is_holding_its_branch(state: WorktreeState) -> bool {
    match state {
        WorktreeState::Creating
        | WorktreeState::Ready
        | WorktreeState::Dirty
        | WorktreeState::Merged => true,
        WorktreeState::Retired | WorktreeState::Failed => false,
    }
}

// The run execution context's mode names which root id is present; both modes carry their branch
// context.
fn execution_mode_clauses() -> String {
    ExecutionMode::VARIANTS
        .iter()
        .map(|&mode| {
            let worktree_clause = match mode {
                // The mount's own checkout has no worktree row.
                ExecutionMode::BoundRoot => "worktree_id IS NULL",
                ExecutionMode::ProvisionedWorktree => {
                    "worktree_id IS NOT NULL AND git_common_dir IS NOT NULL"
                }
            };
            format!(
                "(execution_mode = '{}' AND {worktree_clause} AND branch_context_id IS NOT NULL)",
                <&'static str>::from(mode)
            )
        })
        .collect::<Vec<_>>()
        .join("\n    OR ")
}

fn worktree_schema_sql() -> String {
    let worktree_states = sql_list_of_every::<WorktreeState>();
    let creating = <&'static str>::from(WorktreeState::Creating);
    let branch_releasing_states = BRANCH_RELEASING_STATE_LIST.as_str();
    let execution_modes = sql_list_of_every::<ExecutionMode>();
    let execution_mode_clauses = execution_mode_clauses();
    format!(
        "
-- ---------------------------------------------------------------------------
-- Worktrees, branch contexts and run execution contexts.
-- ---------------------------------------------------------------------------
-- Session and run ids are event-sourced, so they carry no foreign key.
CREATE TABLE worktrees (
  id                    TEXT PRIMARY KEY,
  repo_mount_id         TEXT NOT NULL REFERENCES repo_mounts(id),
  created_by_session_id TEXT NOT NULL,
  created_by_run_id     TEXT,                   -- NULL for a prepare before any run
  branch_name           TEXT NOT NULL,
  base_ref              TEXT NOT NULL,          -- the base the branch was cut from, as given
  fs_root               TEXT NOT NULL,          -- the tree's folder
  -- One verified checkout, repository and Git record. A read-only binding never
  -- creates a registration. An unfinished creation may not have one yet.
  git_registration      TEXT CHECK (git_registration IS NULL OR json_valid(git_registration)),
  creation_base         TEXT CHECK (creation_base IS NULL OR json_valid(creation_base)),
  -- The exact pair and last staged link across an interrupted checkout or
  -- repository move. A checkout move also reserves its destination.
  pending_link          TEXT CHECK (pending_link IS NULL OR json_valid(pending_link)),
  pending_rebuild       TEXT CHECK (pending_rebuild IS NULL OR json_valid(pending_rebuild)),
  state                 TEXT NOT NULL DEFAULT '{creating}'
    CHECK(state IN ({worktree_states})),
  created_at            TEXT NOT NULL,
  updated_at            TEXT NOT NULL,
  -- The commit that holds the branch's own work: the newest commit a check saw on the branch that
  -- changes a path, is no merge commit and neither the base nor its upstream holds, or the tip
  -- where that commit lacks some of that work; while none is recorded and the tip is contained,
  -- the newest commit, amend or pick in the branch's reflog that changes a path and that the base
  -- or its upstream holds. The merged checks run on it once the tip holds no work of its own. NULL
  -- while none was seen, so a branch that only caught up with its base never reads merged.
  own_work_commit       TEXT,
  -- Ordinary retirement leaves this NULL. Unadopted setup stores a digest or
  -- an unverified result. A merged request reserves its original tree with
  -- the request identity, merged commit and digest of checkout and Git state.
  -- Only that request can resume removal. The ordinary sweep skips it.
  retired_setup         TEXT CHECK (retired_setup IS NULL OR json_valid(retired_setup)),
  -- The cleanup decision, original registration, checkout and exact facts and
  -- digests of HEAD, gitdir, commondir and .git are written together before
  -- deletion. A retry can finish only those same entries.
  cleanup_started_at    TEXT,
  cleanup_source        TEXT CHECK (cleanup_source IS NULL OR
                                   (cleanup_started_at IS NOT NULL AND json_valid(cleanup_source))),
  -- Ordinary cleanup stamps a folder gone, kept aside or left on disk.
  -- Merged cleanup stamps only confirmed removal, together with the request
  -- result and named retirement event. An incomplete attempt keeps the slot.
  cleaned_at            TEXT
) STRICT;

CREATE INDEX idx_worktrees_repo ON worktrees(repo_mount_id);
-- Git's own rule: a checkout on disk holds its branch. This index arbitrates a creation race.
CREATE UNIQUE INDEX idx_worktrees_active_branch ON worktrees(repo_mount_id, branch_name)
  WHERE state NOT IN ({branch_releasing_states});

-- A worktree removed with Discard and remove, kept whole until the person deletes it; nothing
-- deletes it on its own. The folder sits in the project's worktrees folder under .removed/, and
-- the commits it names stay pinned in the repository until Put back or Delete now. Put back moves
-- it back into the tree, and what is left of it goes after the answer.
CREATE TABLE removed_worktrees (
  id              TEXT PRIMARY KEY,
  original_worktree_id TEXT NOT NULL,           -- the tree a swept session left behind
  mount_id        TEXT NOT NULL REFERENCES repo_mounts(id),
  project_id      TEXT NOT NULL,                -- the project record the worktree belonged to
  -- The session that made the worktree, carried to the tree a put-back makes.
  created_by_session_id TEXT NOT NULL,
  worktree_name   TEXT NOT NULL,
  original_path   TEXT NOT NULL,                -- where the worktree lived, for Put back
  kept_path       TEXT NOT NULL,                -- the kept folder under the project's .removed/
  branch          TEXT NOT NULL,
  -- 1 when branch is the one the kept HEAD names, or in a rebase the one being rebased; 0 for a
  -- detached HEAD, whose row keeps the worktree's own branch. Set with head_commit.
  is_on_branch    INTEGER NOT NULL DEFAULT 0 CHECK (is_on_branch IN (0, 1)),
  base_ref        TEXT NOT NULL,                -- the worktree's base, carried to its put-back
  -- Set just before the tree moves, from what the copy records; NULL while nothing has moved.
  head_commit     TEXT,
  -- Git's record of the tree as git named it from inside the live tree; set with head_commit.
  record_folder   TEXT,
  -- Set in the tree's retirement write. NULL while the tree is being moved aside: no list shows
  -- the row, and the daemon's start finishes or undoes it.
  removed_at      TEXT,
  size_bytes      INTEGER,                      -- read once after the discard; NULL until read
  size_read_at    TEXT,
  -- Set in the put-back's write: the tree is back, and what is left here goes once it stands
  -- sound or has gone through its own removal, a failure retried at the next cleanup. No foreign
  -- key: a session purge may delete that tree's row, which counts as its own removal.
  restored_worktree_id TEXT,
  -- Written by a put-back before its tree moves and cleared in its record write or once it is
  -- undone; a row still marked names a put-back a crash cut short, which the daemon undoes.
  restoring_to    TEXT,                         -- the folder the tree is being put back at
  restoring_record TEXT,                        -- git's record the put-back made for it
  restoring_branch TEXT,                        -- a branch the put-back makes; NULL keeps its own
  restoring_branch_commit TEXT,                 -- the commit that branch is made at
  CHECK (removed_at IS NULL OR head_commit IS NOT NULL),
  CHECK ((head_commit IS NULL) = (record_folder IS NULL)),
  CHECK ((restoring_to IS NULL) = (restoring_record IS NULL)),
  CHECK ((restoring_branch IS NULL) = (restoring_branch_commit IS NULL)),
  CHECK (restoring_to IS NOT NULL OR restoring_branch IS NULL)
) STRICT;

CREATE INDEX idx_removed_worktrees_project ON removed_worktrees(project_id);

-- A provisioned worktree's row names its worktree; a bound root's names none (the mount's own
-- checkout has no root row).
CREATE TABLE branch_contexts (
  id            TEXT PRIMARY KEY,
  workspace_id  TEXT NOT NULL REFERENCES workspaces(id),
  worktree_id   TEXT REFERENCES worktrees(id),
  base_branch   TEXT,
  head_branch   TEXT,
  upstream_ref  TEXT,
  created_at    TEXT NOT NULL,
  updated_at    TEXT NOT NULL,
  -- A plain project has no branches. A worktree always records both.
  CHECK ((base_branch IS NULL) = (head_branch IS NULL)),
  CHECK (worktree_id IS NULL OR head_branch IS NOT NULL)
) STRICT;

CREATE INDEX idx_branch_contexts_workspace ON branch_contexts(workspace_id);
-- One binding row per (worktree, workspace): the upsert key.
CREATE UNIQUE INDEX idx_branch_contexts_worktree_workspace
  ON branch_contexts(worktree_id, workspace_id) WHERE worktree_id IS NOT NULL;

-- released_at stamps the run-terminal release of the root.
CREATE TABLE run_execution_contexts (
  run_id             TEXT PRIMARY KEY,
  session_id         TEXT NOT NULL,
  workspace_id       TEXT NOT NULL REFERENCES workspaces(id),
  execution_mode     TEXT NOT NULL
                     CHECK(execution_mode IN ({execution_modes})),
  execution_root     TEXT NOT NULL,
  -- The top level of the working tree the run works in, written while the tree
  -- exists, so a snapshot captures the whole tree even from a nested root.
  checkout_root      TEXT NOT NULL,
  -- git rev-parse --git-common-dir (absolute) at creation: the git dir that
  -- outlives a retired worktree, so snapshot refs can still be pruned.
  git_common_dir     TEXT, -- NULL on a plain project
  worktree_id        TEXT REFERENCES worktrees(id),
  -- A bound run may sit inside a registered checkout. Follow that checkout
  -- even after the session changes folders, without claiming its history.
  -- The purge guard protects active runs. Released runs keep their paths
  -- when the enclosing checkout's own row is eventually collected.
  bound_worktree_id  TEXT REFERENCES worktrees(id) ON DELETE SET NULL
                     CHECK (bound_worktree_id IS NULL OR
                            (worktree_id IS NULL AND git_common_dir IS NOT NULL)),
  -- Directory identities observed at admission for every execution folder,
  -- checkout and repository. A linked pair carries the full registration.
  -- Only a verified move renews that pair for live runs. Released runs retain
  -- their evidence. Reading a personal checkout never grants ownership.
  checkout_identity  TEXT NOT NULL CHECK (json_valid(checkout_identity))
                     CHECK (coalesce(worktree_id, bound_worktree_id) IS NULL OR
                            (git_common_dir IS NOT NULL AND
                             json_type(checkout_identity, '$.root.linked') IS 'object')),
  branch_context_id  TEXT REFERENCES branch_contexts(id),
  created_at         TEXT NOT NULL,
  released_at        TEXT,
  -- The first failure that made this execution's checkout unavailable for review.
  point_capture_error TEXT,
  -- A step's approval snapshot survives a rebuild of the steps from the session log.
  review_pauses_json TEXT NOT NULL DEFAULT '{{}}' CHECK(json_valid(review_pauses_json)),
  -- The mode names which root id is present; both modes carry their branch
  -- context.
  CHECK(
    {execution_mode_clauses}
  )
) STRICT;

CREATE INDEX idx_run_execution_contexts_workspace ON run_execution_contexts(workspace_id);
"
    )
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, ErrorCode};

    use crate::git::worktree::test_rows::{
        PARENT_WORKTREE_ID, RunContextRow, create_worktree_tables, insert_worktree_rows,
        worktree_row,
    };

    fn open_worktree_database() -> Connection {
        let connection = Connection::open_in_memory().expect("an in-memory database opens");
        create_worktree_tables(&connection).expect("the workspace and worktree schemas run");
        insert_worktree_rows(&connection);
        connection
    }

    #[test]
    fn retiring_a_worktree_releases_its_branch_for_another() {
        let connection = open_worktree_database();
        let claim = worktree_row("next", "parent", "creating");

        let collision = connection
            .execute_batch(&claim)
            .expect_err("the live tree holds its branch");
        assert_eq!(
            collision.sqlite_error_code(),
            Some(ErrorCode::ConstraintViolation)
        );
        connection
            .execute(
                "UPDATE worktrees SET state = 'retired' WHERE id = ?1",
                [PARENT_WORKTREE_ID],
            )
            .expect("the first tree is retired");
        connection
            .execute_batch(&claim)
            .expect("the retired tree no longer holds the branch");
    }

    #[test]
    fn a_run_context_rejects_missing_checkout_details_and_wrong_worktree_ids() {
        let connection = open_worktree_database();
        let bound_root = RunContextRow::BOUND_ROOT;
        let inconsistent = [
            RunContextRow {
                execution_mode: "provisionedWorktree",
                ..bound_root
            },
            RunContextRow {
                worktree_id: Some(PARENT_WORKTREE_ID),
                ..bound_root
            },
            RunContextRow {
                checkout_root: None,
                ..bound_root
            },
            RunContextRow {
                execution_mode: "provisionedWorktree",
                worktree_id: Some(PARENT_WORKTREE_ID),
                git_common_dir: None,
                ..bound_root
            },
        ];

        for row in inconsistent {
            let error = row
                .insert(&connection)
                .expect_err("the partial context is refused");
            assert_eq!(
                error.sqlite_error_code(),
                Some(ErrorCode::ConstraintViolation),
                "{row:?}: {error}"
            );
        }
        bound_root
            .insert(&connection)
            .expect("the complete context is admitted");
    }
}
