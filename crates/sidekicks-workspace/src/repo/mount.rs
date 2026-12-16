//! A repository mount: its attach, read, detach and re-attach, and its health as every surface
//! reads it.

use std::sync::LazyLock;

use sidekicks_contracts::repo::mount::RepoMountState;

use crate::row_guards::COMMON_DIR_METADATA_PATH;

pub mod attach_notice;
pub mod health;
pub mod reattach;
pub mod service;

/// Another attached mount of the repository the folder holds now, or of the folder's root, on this
/// machine in the mount's place; bound to `@repo_mount_id`, `@common_dir` and `@canonical_root`.
static SELECT_IDENTITY_HOLDER_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT holder.id, holder.project_id
   FROM repo_mounts AS holder
   JOIN repo_mounts AS mount ON mount.id = @repo_mount_id
  WHERE holder.machine_id = mount.machine_id
    AND coalesce(holder.place, '') = coalesce(mount.place, '')
    AND holder.state = '{}'
    AND holder.id <> mount.id
    AND (json_extract(holder.metadata, '{COMMON_DIR_METADATA_PATH}') = @common_dir
         OR holder.canonical_root = @canonical_root)
  ORDER BY holder.id
  LIMIT 1",
        <&'static str>::from(RepoMountState::Attached)
    )
});
