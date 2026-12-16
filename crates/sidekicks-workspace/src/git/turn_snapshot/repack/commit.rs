//! Packing one captured commit and its borrowed objects.

use std::sync::Arc;

use sidekicks_contracts::place::Place;

use super::{CaptureDiagnostic, CapturePacking, CapturedCommit, is_folder_removed};
use crate::git::turn_snapshot::distribution;

impl CapturePacking {
    /// Packs what `captured` borrows from the repository beyond its base's tree into its capture
    /// folder, removes the loose copies, and starts a fold on a task of its own when one is due,
    /// running git for the project at `place`; a folder a purge removed before its turn is left
    /// alone. Never fails: a failure is logged, the capture kept for the folder's next fold or
    /// sweep to pack again, and the remaining steps skipped.
    pub async fn pack(self: &Arc<Self>, place: Option<&Place>, captured: &CapturedCommit) {
        if let Some(distribution) = crate::wsl::distribution_place(place) {
            let task = distribution::Task::Pack(Box::new(captured.clone()));
            if let Err(error) = distribution::request::<()>(&self.git, distribution, task).await {
                CaptureDiagnostic::PackFailed {
                    capture_folder: captured.capture_folder.folder().to_path_buf(),
                    detail: Box::new(error),
                }
                .warn();
            }
            return;
        }
        let capture_folder = &captured.capture_folder;
        let folder = capture_folder.folder().to_path_buf();
        // The commit with its objects, less everything the base's tree holds.
        let mut revisions = format!("{}\n", captured.commit.as_str());
        if let Some(base) = &captured.base {
            revisions.push_str("--not\n");
            revisions.push_str(base.as_str());
            revisions.push('\n');
        }
        let hold = self.folder_lock.acquire(folder.clone()).await;
        if is_folder_removed(&folder).await {
            return;
        }
        let packed = self
            .pack_revisions(place, capture_folder, revisions.into_bytes(), &hold)
            .await;
        drop(hold);
        let counts = match packed {
            Ok(counts) => counts,
            Err(failure) => {
                CaptureDiagnostic::PackFailed {
                    capture_folder: folder.clone(),
                    detail: Box::new(failure),
                }
                .warn();
                self.keep_failed_pack(folder, captured);
                return;
            }
        };
        if self.is_fold_due(&folder, counts.packs) {
            let packing = Arc::clone(self);
            let place = place.cloned();
            // Off the caller's path; a stop that cuts it short loses nothing.
            self.folder_work.spawn(async move {
                if let Err(failure) = packing.fold_when_due(place.as_ref(), folder.clone()).await {
                    CaptureDiagnostic::FoldFailed {
                        capture_folder: folder,
                        detail: Box::new(failure),
                    }
                    .warn();
                }
            });
        }
    }
}
