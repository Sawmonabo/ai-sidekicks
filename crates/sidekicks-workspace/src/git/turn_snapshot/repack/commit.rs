//! Packing one captured commit and its borrowed objects.

use std::io;
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_platforms::wsl;
use sidekicks_std::mutex_lock::lock;

use super::stale_captures::LoosePass;
use super::{
    CaptureDiagnostic, CapturePacking, CapturedCommit, PackingError, SweepStorage,
    is_folder_removed,
};
use crate::git::turn_snapshot::capture_folder::CaptureFolder;
use crate::git::turn_snapshot::distribution::{Location, Task};
use crate::wsl::{Request, Work};

impl CapturePacking {
    /// Packs what `captured` borrows from the repository beyond its base's tree into its capture
    /// folder, removes the loose copies, and starts a fold on a task of its own when one is due,
    /// running git at the owner's place. A folder a purge removed before its turn is left
    /// alone. Never fails: a failure is logged, the capture kept for the folder's next fold or
    /// sweep to pack again, and the remaining steps skipped.
    pub async fn pack(
        self: &Arc<Self>,
        location: Option<(&Place, &Path)>,
        captured: &CapturedCommit,
    ) {
        if let Err(error) = self.pack_current(location, captured).await {
            CaptureDiagnostic::PackFailed {
                capture_folder: captured.capture_folder.folder().to_owned(),
                detail: Box::new(error),
            }
            .warn();
        }
    }

    // A pack queued before a project move may start after it, or wait
    // behind the rename on the old folder's lock. Only a missing folder
    // permits another attempt, after dropping that lock and resolving again.
    async fn pack_current(
        self: &Arc<Self>,
        location: Option<(&Place, &Path)>,
        captured: &CapturedCommit,
    ) -> io::Result<()> {
        let place = location.map(|(place, _)| place);
        let distribution = crate::wsl::distribution_place(place);
        let owner = match location {
            Some((_, owner)) => owner,
            None => captured
                .capture_folder
                .folder()
                .parent()
                .and_then(Path::parent)
                .ok_or(io::ErrorKind::InvalidInput)?,
        };
        let mut current = captured.clone();
        for retry in [false, true] {
            if let Some((lineage, common)) = current.capture_folder.binding() {
                let settled = self.carries().settled(lineage, owner, common).await?;
                if settled != common {
                    let moved = if let Some(distribution) = distribution {
                        let task = Task::Open(Location::new(self.git(), owner, &settled, lineage)?);
                        wsl::request_if_running(
                            self.spawner(),
                            distribution,
                            &Request(Work::Snapshot(task)),
                        )
                        .await?
                        .ok_or(io::ErrorKind::NotConnected)?
                    } else {
                        CaptureFolder::open_existing(self, owner, &settled, lineage).await?
                    };
                    current.capture_folder = moved.ok_or(io::ErrorKind::NotFound)?;
                } else if retry {
                    return Ok(());
                }
            } else if retry {
                return Ok(());
            }
            let attempted = if let Some(distribution) = distribution {
                let folder = wsl::data_relative(self.spawner(), owner)?;
                wsl::write_request::<bool>(
                    self.spawner(),
                    distribution,
                    &folder,
                    &Request(Work::Snapshot(Task::Pack(Box::new(current.clone())))),
                    None::<&()>,
                    wsl::WritePolicy::RunningOnly,
                )
                .await?
            } else {
                self.pack_here(place, &current).await
            };
            if attempted {
                return Ok(());
            }
        }
        Err(io::Error::other(
            "the capture folder moved again during packing",
        ))
    }

    /// False only when the folder disappeared before any write. Its owner
    /// can then resolve a move without replaying a failed pack.
    pub(in crate::git::turn_snapshot) async fn pack_here(
        self: &Arc<Self>,
        place: Option<&Place>,
        captured: &CapturedCommit,
    ) -> bool {
        let capture_folder = &captured.capture_folder;
        let folder = capture_folder.folder().to_path_buf();
        // The commit with its objects, less everything the base's tree holds.
        let mut revisions = format!("{}\n", captured.commit.as_str());
        if let Some(base) = &captured.base {
            revisions.push('^');
            revisions.push_str(base.as_str());
            revisions.push('\n');
        }
        let selected = if let Some(lineage) = capture_folder.lineage() {
            let guest = wsl::guest_folders(self.spawner()).ok().cloned();
            SweepStorage::for_pack(&folder, lineage, guest).await
        } else {
            Err(PackingError::Folder(io::ErrorKind::InvalidInput.into()))
        };
        let hold = self.folder_lock.acquire(folder.clone()).await;
        if is_folder_removed(&folder).await {
            return false;
        }
        let packed = async {
            let storage = selected?;
            // An incomplete sweep may need recovery of other captures too.
            // The current pack and prune always check their own inputs.
            if !lock(&self.swept_folders).contains(&folder) {
                self.select_loose(
                    place,
                    capture_folder,
                    &storage,
                    LoosePass::Retry {
                        recorded: None,
                        point: Some(&captured.point()),
                    },
                    &hold,
                )
                .await?;
            }
            let counts = self
                .pack_revisions(
                    place,
                    capture_folder,
                    revisions.into_bytes(),
                    &storage,
                    &hold,
                )
                .await?;
            storage.confirm().await?;
            Ok::<_, PackingError>((storage, counts))
        }
        .await;
        let (storage, counts) = match packed {
            Ok(result) => result,
            Err(failure) => {
                CaptureDiagnostic::PackFailed {
                    capture_folder: folder.clone(),
                    detail: Box::new(failure),
                }
                .warn();
                self.keep_failed_pack(captured, &hold);
                return true;
            }
        };
        drop(hold);
        if self.is_fold_due(&folder, counts.packs) {
            let packing = Arc::clone(self);
            let place = place.cloned();
            let fold = async move {
                if let Err(failure) = packing.fold_when_due(place.as_ref(), &storage).await {
                    CaptureDiagnostic::FoldFailed {
                        capture_folder: folder,
                        detail: Box::new(failure),
                    }
                    .warn();
                }
            };
            // The native purge waits on this folder's lock. For a guest the
            // one reply must also cover the fold using the guest's own lock.
            if wsl::guest_folders(self.spawner()).is_ok() {
                fold.await;
            } else {
                self.folder_work.spawn(fold);
            }
        }
        true
    }
}
