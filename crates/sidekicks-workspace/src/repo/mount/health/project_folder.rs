//! What the projects list reads of the mounts' health: a project's folder is gone while its
//! mount's last pass read it `unreachable`, and each pass that finds a project's folder gone or
//! back tells the list, so the change rides the re-probe and nothing polls.

use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::{RepoMountHealth, RepoMountId};
use tokio::sync::broadcast;

use super::verdict::RootVerdict;
use super::{AttachedMount, RepoMountHealthReprobe};
use crate::project::folder_health::ProjectFolderHealth;

impl RepoMountHealthReprobe {
    // Tells the projects list of the mount's project when `health` finds its folder gone where
    // `earlier`, the health the mount's last pass read, did not, or back where it was gone.
    pub(super) fn tell_folder_change(
        &self,
        mount: &AttachedMount,
        earlier: Option<&RepoMountHealth>,
        health: &RepoMountHealth,
    ) {
        let Some(project_id) = mount.project_id else {
            return;
        };
        if earlier.is_some_and(is_out_of_reach) == is_out_of_reach(health) {
            return;
        }
        if self.folder_changes.send(project_id).is_err() {
            tracing::debug!(
                %project_id,
                "a project's folder was found gone or back with no projects list open"
            );
        }
    }
}

impl ProjectFolderHealth for RepoMountHealthReprobe {
    fn is_folder_gone(&self, repo_mount_id: RepoMountId) -> bool {
        self.lock_mounts()
            .get(&repo_mount_id)
            .and_then(|memory| memory.health.as_ref())
            .is_some_and(is_out_of_reach)
    }

    fn on_folder_change(&self) -> broadcast::Receiver<ProjectId> {
        self.folder_changes.subscribe()
    }
}

fn is_out_of_reach(health: &RepoMountHealth) -> bool {
    RootVerdict::of(health) == RootVerdict::Unreachable
}
