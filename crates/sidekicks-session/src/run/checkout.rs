//! A run's checkout: where it works, the checkout that holds that folder, and the place, mount and
//! mount lineage of the repository it was mounted from, read from its execution context. A chat's
//! own folder writes no context, so a chat's run reads none here.

use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_store::database::stored_column::{place_column, text_column};
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;

/// The statements [`read_run_checkout`] prepares on a pooled connection: the run's checkout, place,
/// mount and lineage.
pub const RUN_CHECKOUT_STATEMENT_CAPACITY: usize = 1;

// The run's checkout and the place, mount and lineage of the repository it was mounted from, by its
// execution context, whatever the mount's state.
const SELECT_RUN_CHECKOUT_SQL: &str = "SELECT context.execution_root, context.checkout_root,
       mount.place, mount.id, mount.lineage_id, context.git_common_dir IS NULL
  FROM run_execution_contexts AS context
  JOIN workspaces AS workspace ON workspace.id = context.workspace_id
  JOIN repo_mounts AS mount ON mount.id = workspace.repo_mount_id
 WHERE context.run_id = @run_id";

/// Where a run works and the place git runs for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunCheckout {
    /// Where the run executes: the worktree, or the bound folder of a bound root.
    pub execution_root: PathBuf,
    /// The top level of the working tree holding the execution root.
    pub checkout_root: PathBuf,
    /// Where git runs for the repository, `None` on macOS and Linux.
    pub place: Option<Place>,
    /// The mount the checkout is on, which a command window records.
    pub repo_mount_id: RepoMountId,
    /// That mount's lineage, which the checkout's capture folder is named for.
    pub lineage_id: RepoMountId,
    /// Whether the run started before the project had Git.
    pub is_plain: bool,
}

/// The checkout the run `run_key` names works in, an agent run's or a workflow run's, `None` for a
/// run with no execution context. Fails as SQLite does, or when a stored place does not read.
pub fn read_run_checkout(
    reader: &Connection,
    run_key: RunContextKey,
) -> rusqlite::Result<Option<RunCheckout>> {
    reader
        .prepare_cached(SELECT_RUN_CHECKOUT_SQL)?
        .query_row(named_params! { "@run_id": run_key.to_string() }, |row| {
            Ok(RunCheckout {
                execution_root: PathBuf::from(row.get::<_, String>(0)?),
                checkout_root: PathBuf::from(row.get::<_, String>(1)?),
                place: place_column(row, 2)?,
                repo_mount_id: text_column(row, 3, |text| RepoMountId::new(&text))?,
                lineage_id: text_column(row, 4, |text| RepoMountId::new(&text))?,
                is_plain: row.get(5)?,
            })
        })
        .optional()
}
