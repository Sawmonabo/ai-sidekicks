//! Rebase each active run from its own checkout and execution folder.
//! A workflow can outlive a change of its session's working folder.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use rusqlite::named_params;
use serde::Serialize;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::text_column;

use super::{MovedTree, MovedTreeReadError};
use crate::folder::moved_path::rebased_path;
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::source::CheckoutIdentity;
use crate::git::worktree::occupancy::repository_mounts_of;
use crate::git::worktree::tree_records::ownership::{RegisteredWorktree, TreeRegistration};
use crate::service::checkout::verify_checkout_path;
use crate::trust_envelope::same_location;

static LIVE_IN_REPOSITORY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "released_at IS NULL AND git_common_dir = @common
           AND workspace_id IN (SELECT id FROM workspaces WHERE repo_mount_id IN ({}))",
        repository_mounts_of("@repo_mount_id"),
    )
});

static SELECT_RUNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT run_id, execution_root, checkout_root, checkout_identity
           FROM run_execution_contexts WHERE {}
            AND coalesce(worktree_id, bound_worktree_id) = @tree",
        LIVE_IN_REPOSITORY.as_str()
    )
});

static MOVE_RUNS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE run_execution_contexts
            SET execution_root = json_extract(change.value, '$.next'), checkout_root = @new_root,
                checkout_identity = json_set(checkout_identity, '$.root.linked', json(@after))
           FROM json_each(@moves) AS change WHERE {}
            AND coalesce(worktree_id, bound_worktree_id) = @tree
            AND json_extract(checkout_identity, '$.root.linked') = @before
            AND checkout_identity = json_extract(change.value, '$.observed')
            AND run_id = json_extract(change.value, '$.run')
            AND execution_root = json_extract(change.value, '$.root')
            AND checkout_root = json_extract(change.value, '$.checkout')
         RETURNING session_id",
        LIVE_IN_REPOSITORY.as_str()
    )
});

// A release while the new names were being checked is harmless. A newly
// admitted run at an old name must force the transfer to retry.
static LEFT_BEHIND: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM run_execution_contexts WHERE {}
            AND (coalesce(worktree_id, bound_worktree_id) = @tree
                 OR checkout_root IN (SELECT value FROM json_each(@names)))
            AND checkout_root <> @new_root LIMIT 1",
        LIVE_IN_REPOSITORY.as_str()
    )
});

#[derive(Serialize)]
struct RunMove {
    run: String,
    root: String,
    checkout: String,
    next: String,
    observed: String,
}

/// A run's names must stay paired with its exact checkout even if its
/// workspace now points elsewhere. Verify every distinct execution root
/// before publishing the moves. Refuse a redirected or missing subfolder.
pub(super) async fn checked_moves(
    git: &GitRunner,
    reads: &DatabaseReadPool,
    moved: &MovedTree,
    owner: &RegisteredWorktree,
    next_owner: &TreeRegistration,
) -> io::Result<[WriteStatement; 2]> {
    let common = owner.common.as_path();
    let mount = moved.repo_mount_id;
    let tree = moved.worktree_id;
    let common_text = common.to_string_lossy().into_owned();
    let runs = reads
        .read(ReadLength::Short, move |connection| {
            let mut statement = connection.prepare_cached(&SELECT_RUNS)?;
            let rows = statement.query_map(
                named_params! {
                    "@repo_mount_id": mount.text().as_str(),
                    "@tree": tree.text().as_str(),
                    "@common": common_text,
                },
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        text_column(row, 3, CheckoutIdentity::parse)?,
                    ))
                },
            )?;
            Ok::<_, MovedTreeReadError>(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .map_err(io::Error::other)?;
    let place = moved.place.as_ref();
    let mut checked = HashMap::new();
    let mut moves = Vec::new();
    let mut names = vec![moved.old_root.clone()];
    for (run, root, checkout, identity) in runs {
        let old = Path::new(&checkout);
        if !same_location(place, old, &moved.old_root) {
            return Err(io::Error::other("a run no longer names the moved checkout"));
        }
        let next = rebased_path(place, Path::new(&root), old, &moved.new_root)
            .ok_or_else(|| io::Error::other("a run is outside its recorded checkout"))?;
        let current = match checked.entry(next.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                verify_checkout_path(git, place, Path::new(&next), &moved.new_root, Some(common))
                    .await
                    .map_err(io::Error::other)?;
                let current = CheckoutIdentity::sample(
                    git,
                    place,
                    Path::new(&next),
                    &moved.new_root,
                    Some(common),
                )
                .await?;
                entry.insert(current)
            }
        };
        if identity.linked() != Some(&owner.registration)
            || current.linked() != Some(next_owner)
            || !identity.same_execution_folder(current)
        {
            return Err(io::Error::other(
                "a run's working folder changed during the move",
            ));
        }
        names.push(PathBuf::from(&checkout));
        moves.push(RunMove {
            run,
            root,
            checkout,
            next,
            observed: identity.text(),
        });
    }
    let mount = text_binding("@repo_mount_id", mount.text().as_str());
    let common = text_binding("@common", &common.to_string_lossy());
    let new_root = text_binding("@new_root", &moved.new_root.to_string_lossy());
    Ok([
        WriteStatement {
            sql: Cow::Borrowed(MOVE_RUNS.as_str()),
            bindings: StatementBindings::Named(vec![
                mount.clone(),
                common.clone(),
                text_binding("@before", &owner.registration.text()),
                text_binding("@after", &next_owner.text()),
                text_binding("@tree", tree.text().as_str()),
                new_root.clone(),
                json_list_binding("@moves", &moves),
            ]),
            expected_row_count: None,
        },
        WriteStatement {
            sql: Cow::Borrowed(LEFT_BEHIND.as_str()),
            bindings: StatementBindings::Named(vec![
                mount,
                common,
                new_root,
                text_binding("@tree", tree.text().as_str()),
                json_list_binding("@names", &names),
            ]),
            expected_row_count: Some(0),
        },
    ])
}
