//! Fold only the packs in the original capture store, under its packing lock.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::place::Place;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use super::{
    CapturePacking, FOLD_TIMEOUT, PACK_SIZE_LIMIT_PIN, PATH_WALK_PIN, PackingError, SweepStorage,
    is_folder_removed,
};
use crate::git::process::GitCall;
use crate::git::process::version::GitFeature;
use crate::git::turn_snapshot::capture::CORE_FSYNC_PIN;
use crate::git::turn_snapshot::capture_folder::in_git_folder;

/// The packs a capture folder may hold before a fold is due, when no fold has run there yet.
const FOLD_PACK_THRESHOLD: u64 = 10;

/// How long a folder whose fold failed waits before a fold is due there again, so a failing fold
/// is not run again at every capture.
const FOLD_RETRY_WAIT: Duration = Duration::from_hours(1);

impl CapturePacking {
    /// Whether this folder has enough new packs and no recent failure.
    pub(super) fn is_fold_due(&self, folder: &Path, packs: u64) -> bool {
        let left = lock(&self.packs_left_by_fold).get(folder).copied();
        let since_failure = lock(&self.failed_folds).get(folder).map(Instant::elapsed);
        since_failure.is_none_or(|elapsed| elapsed >= FOLD_RETRY_WAIT)
            && packs > left.unwrap_or(0).max(FOLD_PACK_THRESHOLD)
    }

    // Whether the git for `place` can fold; a git that cannot is reported once and the fold
    // skipped. Fails when the version cannot be read.
    async fn can_fold(&self, place: Option<&Place>) -> Result<bool, PackingError> {
        let version = self.git.version(place, GitFeature::RepackGeometric).await?;
        if version.has(GitFeature::RepackGeometric) {
            return Ok(true);
        }
        self.floor_reports
            .report_once(place, version, GitFeature::RepackGeometric);
        Ok(false)
    }

    /// Fold only once the store has been swept or made here. Reject changes while waiting.
    pub(super) async fn fold_when_due(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
    ) -> Result<(), PackingError> {
        let folder = storage.folder();
        let hold = self.folder_lock.acquire(folder.to_owned()).await;
        if is_folder_removed(folder).await || !lock(&self.swept_folders).contains(folder) {
            return Ok(());
        }
        storage.confirm().await?;
        self.fold_held(place, storage, &hold).await
    }

    /// Retry failed packs under the folder hold and fold only when still due.
    /// Keep the retry delay on a failed fold.
    pub(super) async fn fold_held(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<(), PackingError> {
        let folder = storage.folder();
        self.pack_failed_captures(place, storage, None, hold)
            .await?;
        let counts = self.count_objects(place, folder, hold).await?;
        // A completed commit may still be waiting for its own pack. Leave it loose so a
        // failure or interruption can still be recovered by the next sweep.
        if counts.loose != 0 || !self.is_fold_due(folder, counts.packs) {
            return Ok(());
        }
        let folded = match self.can_fold(place).await {
            Ok(true) => self.fold(place, storage, hold).await,
            Ok(false) => return Ok(()),
            Err(failure) => Err(failure),
        };
        // A folder removed while its fold ran, as a purge removes its owner's, has its entries
        // forgotten, so none is kept for it here. The check is made under the lock the purge's
        // forgetting takes, so a purge that removes the folder after it forgets what this keeps.
        storage.confirm().await?;
        let mut failed_folds = lock(&self.failed_folds);
        match &folded {
            Ok(()) => {
                failed_folds.remove(folder);
            }
            Err(_) if matches!(folder.try_exists(), Ok(false)) => {}
            Err(_) => {
                failed_folds.insert(folder.to_path_buf(), Instant::now());
            }
        }
        folded
    }

    // Fold this folder under the fold bound and remember how many packs remain.
    async fn fold(
        &self,
        place: Option<&Place>,
        storage: &Arc<SweepStorage>,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<(), PackingError> {
        let folder = storage.folder();
        // No alternate attached, and never `-l`, which with a store attached would leave out every
        // object that store holds; `-n` writes neither `info/refs` nor `objects/info/packs`, and no
        // bitmap is written, which a `pack.writeBitmaps` setting would otherwise fail on. Never
        // `-a`, `-A` or `-m`, which fail on a folder whose objects are borrowed.
        let arguments = in_git_folder(
            folder,
            &[&CORE_FSYNC_PIN, &PACK_SIZE_LIMIT_PIN, &PATH_WALK_PIN],
            &[
                "repack",
                "--geometric=2",
                "-d",
                "-n",
                "-q",
                "--no-write-bitmap-index",
            ],
        );
        storage.before_prune().await?;
        self.git
            .run_within(place, GitCall::read(arguments), FOLD_TIMEOUT)
            .await?;
        let left = self.count_objects(place, folder, hold).await?;
        storage.confirm().await?;
        lock(&self.packs_left_by_fold).insert(folder.to_path_buf(), left.packs);
        Ok(())
    }
}
