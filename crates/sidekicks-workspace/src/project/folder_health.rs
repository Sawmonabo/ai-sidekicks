//! Whether each project's folder is there, as the mounts' health re-probe last read it, which the
//! projects list reads beside each project's row and follows for the change.

use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::RepoMountId;
use tokio::sync::broadcast;

/// The mounts' health as the service last read it, read for each project's folder.
pub trait ProjectFolderHealth: Send + Sync {
    /// Whether the last read of the mount `repo_mount_id` found its folder out of reach; `false`
    /// before its first read.
    fn is_folder_gone(&self, repo_mount_id: RepoMountId) -> bool;

    /// Whether the most recent distribution inventory no longer includes this place.
    fn is_distribution_removed(&self, place: &sidekicks_contracts::place::WslPlace) -> bool;

    /// A receiver of each project whose folder a read found gone or back, from now on; on a lag,
    /// every project is to be read again, since a change was missed.
    fn on_folder_change(&self) -> broadcast::Receiver<ProjectId>;
}
