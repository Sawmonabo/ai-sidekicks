//! The folders whose move or deletion is under way, in which no setup step starts: a removal marks
//! its folder, ends the commands running there and keeps the mark until its move lands.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use notify::Watcher;

use super::{
    REMOVAL_END_GRACE, REMOVED_END_REASON, RunningCommand, WorktreeSetupError, WorktreeSetupRunner,
    end_all,
};
use crate::folder::canonical_path::folder_key;
use crate::git::process::GitRunner;
use crate::git::worktree::path_holds::PathHold;
use crate::git::worktree::removal::{FolderAction, FolderProcessHold, FolderProcessOwner};
use crate::trust_envelope::is_contained_within;
use sidekicks_contracts::place::Place;
use sidekicks_platforms::DistributionPath;

impl<W: Watcher + Send + 'static> WorktreeSetupRunner<W> {
    /// Ends every running setup command whose tree is `folder` or inside it: each is asked to
    /// stop and ended after a grace, its step failing as removed; answers once each has exited and
    /// every other step in flight there has ended, with a hold under which no step starts in the
    /// folder and a retry there is refused. The caller supplies the canonical key.
    async fn hold_processes_in_folder(
        &self,
        folder_key: &Path,
        action: FolderAction,
    ) -> Result<PathHold, WorktreeSetupError> {
        let folder_key = if sidekicks_platforms::distribution_of(folder_key).is_some() {
            folder_key.to_owned()
        } else {
            crate::folder::canonical_path::canonical_folder_path(folder_key)
                .await
                .map_err(WorktreeSetupError::Folder)?
        };
        // Marked under the lock the commands and steps are read under, so a step either is read
        // here or sees the mark before it starts.
        let (hold, running) = {
            let state = self.shared.lock();
            let hold = state.closing_folders.hold(&folder_key);
            let running: Vec<RunningStep> = state
                .cards
                .values()
                .filter_map(|card| {
                    Some(RunningStep {
                        tree_path: card.made.as_ref()?.tree_path.clone(),
                        place: card.made.as_ref()?.place.clone(),
                        command: card.running_command.clone(),
                        step_running: card.step_in_flight.clone()?,
                    })
                })
                .collect();
            (hold, running)
        };
        let mut in_folder = Vec::new();
        for step in running {
            if is_contained_within(
                &tree_key_of(&self.shared.deps.git, step.place.as_ref(), &step.tree_path).await,
                &folder_key,
            ) {
                in_folder.push(step);
            }
        }
        if action == FolderAction::RequireIdle && !in_folder.is_empty() {
            return Err(WorktreeSetupError::Folder(
                std::io::ErrorKind::ResourceBusy.into(),
            ));
        }
        let commands: Vec<Arc<RunningCommand>> = in_folder
            .iter()
            .filter_map(|step| step.command.clone())
            .collect();
        end_all(
            &commands,
            super::StepFailure::Error(REMOVED_END_REASON.into()),
            REMOVAL_END_GRACE,
        )
        .await?;
        // The step's sender drops as it ends.
        for mut step in in_folder {
            while step.step_running.changed().await.is_ok() {}
        }
        Ok(hold)
    }
}

impl<W: Watcher + Send + 'static> FolderProcessOwner for WorktreeSetupRunner<W> {
    fn hold_processes_in_folder<'a>(
        &'a self,
        folder: &'a Path,
        action: FolderAction,
    ) -> BoxFuture<'a, Result<FolderProcessHold, Box<dyn Error + Send + Sync>>> {
        // The removal keeps the hold until its move or deletion lands, so no step starts there.
        Box::pin(async move {
            let hold = WorktreeSetupRunner::hold_processes_in_folder(self, folder, action).await?;
            Ok(Box::new(hold) as FolderProcessHold)
        })
    }
}

// A card's step in flight: its tree, its command if it runs one, and the reader that closes once
// the step ends.
struct RunningStep {
    tree_path: PathBuf,
    place: Option<Place>,
    command: Option<Arc<RunningCommand>>,
    step_running: tokio::sync::watch::Receiver<()>,
}

/// The key a tree's folder is compared by: resolved, or as written when it cannot be resolved,
/// behind a refused permission or an unresponsive mount.
pub(super) async fn tree_key_of(
    git: &GitRunner,
    place: Option<&Place>,
    tree_path: &Path,
) -> PathBuf {
    match folder_key(git, place, tree_path).await {
        Ok(tree_key) => tree_key,
        Err(error) => {
            tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "a setup tree's folder could not be resolved, so it is compared as written"
            );
            match crate::wsl::distribution_place(place) {
                Some(distribution) => DistributionPath {
                    distro: distribution.distro.as_str().to_owned(),
                    linux_path: tree_path.to_string_lossy().into_owned(),
                }
                .windows_path(),
                None => tree_path.to_path_buf(),
            }
        }
    }
}
