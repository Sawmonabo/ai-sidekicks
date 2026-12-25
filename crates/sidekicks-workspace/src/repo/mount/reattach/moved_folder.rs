//! A lost project follows the chosen folder. A recorded first commit must be present there.
//! Git repairs the links to any worktrees. A plain project works directly in the new root.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use notify::Watcher;
use rusqlite::{Connection, OptionalExtension, named_params};
use serde_json::{Map, Value};
use sidekicks_contracts::repo::folders::{RepoMountMoveRequest, RepoMountReattachResponse};
use sidekicks_contracts::repo::mount::{RepoMountHealth, RepoMountId, WorkspaceId, WorkspaceState};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::stored_column::text_column;

use super::write::RebasedWorkspace;
use super::{ReattachTarget, RepoMountReattachError, RepoMountReattachService};
use crate::folder::moved_path::rebased_path;
use crate::repo::errors::RepoRefusal;
use crate::repo::mount::service::wire_root;
use crate::row_guards::{
    BOUND_ROOT_METADATA_PATH, CHECKOUT_ROOT_METADATA_PATH, ROOT_COMMIT_METADATA_PATH,
};

static SELECT_ROOT_COMMIT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT json_extract(metadata, '{ROOT_COMMIT_METADATA_PATH}') FROM repo_mounts
  WHERE id = @repo_mount_id"
    )
});

// The stored paths of the mount's live workspaces.
static SELECT_WORKSPACE_PATHS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id, fs_root, json_extract(metadata, '{BOUND_ROOT_METADATA_PATH}'),
        json_extract(metadata, '{CHECKOUT_ROOT_METADATA_PATH}')
   FROM workspaces
  WHERE repo_mount_id = @repo_mount_id AND state <> '{}'
  ORDER BY id",
        <&'static str>::from(WorkspaceState::Archived)
    )
});

// The member names under the paths' `$.`, so each key and its path are one fact.
const BOUND_ROOT_METADATA_KEY: &str = BOUND_ROOT_METADATA_PATH.split_at(2).1;
const CHECKOUT_ROOT_METADATA_KEY: &str = CHECKOUT_ROOT_METADATA_PATH.split_at(2).1;

// One live workspace's stored paths.
struct WorkspacePaths {
    workspace_id: WorkspaceId,
    fs_root: Option<String>,
    bound_root: Option<String>,
    checkout_root: Option<String>,
}

impl<W: Watcher + Send + 'static> RepoMountReattachService<W> {
    /// Moves a lost mount to the picked folder if it holds any recorded first commit, answering
    /// the new mount. The project, sessions and workspaces retain their ids. A refusal leaves
    /// the mount unchanged but may have repaired links. Refusals include `repoMount.notFound`
    /// for a mount that is not attached, `repoMount.managed`
    /// for a chat's managed workspace, `repoMount.reattachRefused` when the mount reads `healthy`,
    /// the distribution refusal for a missing or unsupported distribution,
    /// `repoMount.rootResolutionFailed` for a folder attach would refuse,
    /// `repoMount.repositoryDiffers` when the folder lacks a recorded first commit,
    /// `repoMount.reattachConflict` while a run is live in the project,
    /// `repoMount.alreadyAttached` when another mount holds the repository or the folder, and
    /// `repoMount.rootResolutionFailed` when git's repair of the moved checkout's worktrees does
    /// not finish. Fails as [`Self::reattach`] fails after its write.
    pub async fn move_to_folder(
        &self,
        request: &RepoMountMoveRequest,
    ) -> Result<RepoMountReattachResponse, RepoMountReattachError> {
        let repo_mount_id = request.repo_mount_id;
        let mount = self.require_project_mount(repo_mount_id).await?;
        match self.probe_health(&mount).await? {
            RepoMountHealth::Unreachable { .. } | RepoMountHealth::IdentityMismatch { .. } => {}
            RepoMountHealth::Healthy { .. } => {
                return Err(RepoRefusal::ReattachRefused { repo_mount_id }.into());
            }
        }
        let (local_path, place) = crate::wsl::locate(
            self.resolver.git.spawner(),
            &request.local_path,
            request.place.as_ref(),
        )
        .await?;
        if mount.place != place {
            return Err(RepoRefusal::RepositoryDiffers { repo_mount_id }.into());
        }
        let resolution = self
            .resolver
            .resolve_project_root(place.as_ref(), Path::new(local_path.as_str()))
            .await?;
        wire_root(&resolution.canonical_root)?;

        let (root_commit, workspaces) = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, RepoMountReattachError>((
                    read_recorded_root_commit(connection, repo_mount_id)?,
                    read_workspace_paths(connection, repo_mount_id)?,
                ))
            })
            .await?;
        let root_commit = if let Some(commit) = root_commit {
            if resolution.common_folder.is_none()
                || !self
                    .resolver
                    .holds_commit(mount.place.as_ref(), &resolution.canonical_root, &commit)
                    .await?
            {
                return Err(RepoRefusal::RepositoryDiffers { repo_mount_id }.into());
            }
            Some(commit)
        } else if resolution.common_folder.is_some() {
            self.resolver
                .read_root_commit(mount.place.as_ref(), &resolution.canonical_root)
                .await?
        } else {
            None
        };

        let rebased_workspaces = workspaces
            .into_iter()
            .filter(|_| resolution.common_folder.is_some())
            .filter_map(|paths| {
                rebase_workspace(
                    paths,
                    mount.place.as_ref(),
                    &mount.canonical_root,
                    &resolution.canonical_root,
                )
            })
            .collect();
        let target = ReattachTarget {
            local_path: PathBuf::from(local_path.as_str()),
            canonical_root: resolution.canonical_root,
            common_folder: resolution.common_folder,
            root_commit,
            rebased_workspaces,
        };
        self.commit(&mount, target).await
    }
}

// The workspace's paths that sit inside `old_root`, carried into `new_root`; `None` when none does.
fn rebase_workspace(
    paths: WorkspacePaths,
    place: Option<&sidekicks_contracts::place::Place>,
    old_root: &Path,
    new_root: &Path,
) -> Option<RebasedWorkspace> {
    let rebase = |path: Option<&str>| {
        path.and_then(|path| rebased_path(place, Path::new(path), old_root, new_root))
    };
    let fs_root = rebase(paths.fs_root.as_deref());
    let mut metadata_patch = Map::new();
    for (key, path) in [
        (BOUND_ROOT_METADATA_KEY, paths.bound_root.as_deref()),
        (CHECKOUT_ROOT_METADATA_KEY, paths.checkout_root.as_deref()),
    ] {
        if let Some(rebased) = rebase(path) {
            metadata_patch.insert(key.to_owned(), Value::String(rebased));
        }
    }
    if fs_root.is_none() && metadata_patch.is_empty() {
        return None;
    }
    Some(RebasedWorkspace {
        workspace_id: paths.workspace_id,
        read_fs_root: paths.fs_root,
        fs_root,
        metadata_patch: Value::Object(metadata_patch).to_string(),
    })
}

fn read_recorded_root_commit(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Option<String>, RepoMountReattachError> {
    Ok(connection
        .prepare_cached(&SELECT_ROOT_COMMIT_SQL)?
        .query_row(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

fn read_workspace_paths(
    connection: &Connection,
    repo_mount_id: RepoMountId,
) -> Result<Vec<WorkspacePaths>, RepoMountReattachError> {
    Ok(connection
        .prepare_cached(&SELECT_WORKSPACE_PATHS_SQL)?
        .query_map(
            named_params! { "@repo_mount_id": repo_mount_id.text().as_str() },
            |row| {
                Ok(WorkspacePaths {
                    workspace_id: text_column(row, 0, |text| WorkspaceId::new(&text))?,
                    fs_root: row.get(1)?,
                    bound_root: row.get(2)?,
                    checkout_root: row.get(3)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?)
}
