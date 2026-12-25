//! The workspace rows that worktree and run rows point at, for tests that keep foreign keys on: a
//! project, its mount and a workspace on it, and a chat's managed folder with its hold.

use std::path::Path;

use rusqlite::{Connection, params};
use sidekicks_contracts::project::ProjectState;
use sidekicks_contracts::repo::mount::{ExecutionMode, RepoMountId};

#[cfg(test)]
use crate::schema::WORKSPACE_SCHEMA_SQL;

/// When every parent row was made.
pub const PARENT_ROWS_AT: &str = "2026-10-14T09:30:00.000Z";

/// The mount [`insert_workspace_rows`] stores, an id that reads as a mount's.
pub(crate) const WORKSPACE_MOUNT_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4ef0";

/// [`WORKSPACE_MOUNT_ID`] as an id: the lineage of the workspace rows' mount, which a capture of
/// their checkout opens its capture folder by.
pub fn workspace_mount_id() -> RepoMountId {
    RepoMountId::new(WORKSPACE_MOUNT_ID).expect("the fixture's mount id is a UUID")
}

/// Creates the workspace tables the rows sit in. Fails as SQLite does.
#[cfg(test)]
pub(crate) fn create_workspace_tables(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(&WORKSPACE_SCHEMA_SQL)
}

/// The registration for a test's linked checkout. Panics on a missing or
/// unverified worktree, before its lifecycle is changed by the test.
pub async fn worktree_registration(git: &crate::git::process::GitRunner, tree: &Path) -> String {
    use crate::git::worktree::tree_records::ownership::{RegistrationRead, read_registration};

    read_registration(git, None, tree, RegistrationRead::Register)
        .await
        .expect("the linked worktree is readable")
        .expect("Git registered the worktree")
        .text()
}

/// The rows of a project `id` with no setup steps and its attached mount `id` of `/repos/app` in
/// `place`, `NULL` with none; each project is its own, since a project has one attached mount.
pub fn project_and_mount_rows(id: &str, place: Option<&str>) -> [String; 2] {
    let active = <&'static str>::from(ProjectState::Active);
    let place = place.map_or_else(|| "NULL".to_owned(), |place| format!("'{place}'"));
    [
        format!(
            "INSERT INTO projects (id, name, slug, folder_path, state, setup, place, created_at, \
             updated_at) VALUES ('{id}', 'app', '{id}', '/repos/app', '{active}', \
             '{{\"filesToCopy\":[],\"commands\":[]}}', {place}, '{PARENT_ROWS_AT}', \
             '{PARENT_ROWS_AT}')"
        ),
        format!(
            "INSERT INTO repo_mounts (id, machine_id, local_path, canonical_root, place, \
             project_id, lineage_id, attached_at, updated_at) VALUES ('{id}', 'machine', \
             '/repos/app', '/repos/app', {place}, '{id}', '{id}', '{PARENT_ROWS_AT}', \
             '{PARENT_ROWS_AT}')"
        ),
    ]
}

/// Stores the project and its mount [`WORKSPACE_MOUNT_ID`] of `/repos/app` and the workspace
/// `workspace` of session `session` on that mount.
pub(crate) fn insert_workspace_rows(connection: &Connection) {
    let provisioned = <&'static str>::from(ExecutionMode::ProvisionedWorktree);
    let workspace = format!(
        "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, created_at, \
         updated_at) VALUES ('workspace', 'session', '{WORKSPACE_MOUNT_ID}', '{provisioned}', \
         '{PARENT_ROWS_AT}', '{PARENT_ROWS_AT}')"
    );
    for row in project_and_mount_rows(WORKSPACE_MOUNT_ID, None)
        .iter()
        .chain([&workspace])
    {
        connection
            .execute_batch(row)
            .expect("a workspace row is admitted");
    }
}

/// Stores the managed mount `mount_id` of the folder `root`, made for session `session_id`, and
/// that session's hold on it, as a chat's folder is admitted.
pub fn insert_held_managed_mount(
    connection: &Connection,
    mount_id: &str,
    root: &Path,
    session_id: &str,
) {
    let root = root.to_string_lossy();
    connection
        .execute(
            "INSERT INTO repo_mounts (id, machine_id, local_path, canonical_root, origin, \
             managed_session_id, lineage_id, attached_at, updated_at) \
             VALUES (?1, 'machine', ?2, ?2, 'managed', ?3, ?1, ?4, ?4)",
            params![mount_id, root, session_id, PARENT_ROWS_AT],
        )
        .expect("the managed mount is admitted");
    connection
        .execute(
            "INSERT INTO managed_folder_holds (repo_mount_id, session_id) VALUES (?1, ?2)",
            params![mount_id, session_id],
        )
        .expect("the session's hold is admitted");
}
