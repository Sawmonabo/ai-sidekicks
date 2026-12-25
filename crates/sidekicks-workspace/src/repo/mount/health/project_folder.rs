//! What the projects list reads of the mounts' health: a project's folder is gone while its
//! mount's last pass read it `unreachable`, and each pass that finds a project's folder gone or
//! back tells the list, so the change rides the re-probe and nothing polls.

use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::{RepoMountHealth, RepoMountId};
use sidekicks_platforms::wsl;
use sidekicks_std::mutex_lock::lock;
use std::collections::HashSet;
use tokio::sync::broadcast;

use super::verdict::RootVerdict;
use super::{AttachedMount, RepoMountHealthReprobe};
use crate::project::folder_health::ProjectFolderHealth;

impl RepoMountHealthReprobe {
    /// Skip sleeping guests before scheduling. Each pass checks again under the mount lock.
    pub(super) fn awake_mounts(&self, mounts: Vec<AttachedMount>) -> Vec<RepoMountId> {
        mounts
            .into_iter()
            .filter(|mount| match &mount.place {
                Some(Place::Wsl(place)) => wsl::is_live(self.resolver.git.spawner(), place),
                _ => true,
            })
            .map(|mount| mount.id)
            .collect()
    }

    /// Refresh the distribution list, keeping the last reading on failure.
    pub(super) async fn read_distributions(&self, mounts: &[AttachedMount]) {
        if !mounts
            .iter()
            .any(|mount| matches!(&mount.place, Some(Place::Wsl(_))))
        {
            return;
        }
        let list = match wsl::distributions(self.resolver.git.spawner()).await {
            Ok(list) => list,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "retaining the last distribution inventory"
                );
                return;
            }
        };
        let present: HashSet<_> = list.into_iter().map(|row| row.place).collect();
        let mut reading = lock(&self.distributions);
        for mount in mounts {
            let (Some(project), Some(Place::Wsl(place))) = (mount.project_id, &mount.place) else {
                continue;
            };
            let was_present = reading.as_ref().is_none_or(|old| old.contains(place));
            if was_present != present.contains(place) && self.folder_changes.send(project).is_err()
            {
                tracing::debug!(%project,"a distribution changed with no projects list open");
            }
        }
        *reading = Some(present);
    }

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

    fn is_distribution_removed(&self, place: &WslPlace) -> bool {
        lock(&self.distributions)
            .as_ref()
            .is_some_and(|known| !known.contains(place))
    }

    fn on_folder_change(&self) -> broadcast::Receiver<ProjectId> {
        self.folder_changes.subscribe()
    }
}

fn is_out_of_reach(health: &RepoMountHealth) -> bool {
    RootVerdict::of(health) == RootVerdict::Unreachable
}
