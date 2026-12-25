//! The start every capture shares: the git checked against the features the capture needs, the
//! supplied checkout checked against the live tree, whether it is sparse, the checkout's lock taken
//! and its capture folder opened, so an old git or a wrong checkout writes nothing.

use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::{path_from_program_output, real_path};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};

use crate::folder::canonical_path::canonical_folder_path;
use crate::git::process::version::GitFeature;
use crate::git::process::{GitCall, GitError, GitRunner, in_folder, strip_line_end};
use crate::git::turn_snapshot::capture::{CheckoutCaptureInput, GitFloorReports};
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, plain_capture_folder};
use crate::git::turn_snapshot::capture_steps::{
    CaptureStepError, SnapshotCheckout, detect_sparse_root, joined,
};
use crate::git::turn_snapshot::diagnostics::CaptureStep;
use crate::git::turn_snapshot::repack::CapturePacking;

/// A checkout held for one capture: its verified top level, its repository's common git folder,
/// its capture folder, whether it is sparse, and the hold on its lock, which releases the checkout
/// when it drops.
pub(crate) struct HeldCheckout<'lock> {
    /// The checkout's top level, symlinks resolved.
    pub(crate) root: PathBuf,
    /// The repository's common git folder, as git names it.
    pub(crate) common_folder: PathBuf,
    /// The owner's capture folder for the checkout's repository.
    pub(crate) capture_folder: CaptureFolder,
    /// Whether the checkout is sparse.
    pub(crate) is_sparse_root: bool,
    /// The hold on the checkout's lock.
    pub(crate) hold: KeyHold<'lock, PathBuf>,
}

impl HeldCheckout<'_> {
    /// Reject the completed read before publishing it if the binding changed.
    pub(super) async fn recheck(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        input: &CheckoutCaptureInput,
    ) -> Result<(), CaptureStepError> {
        if let Some(common) = input.source.verify(git, place).await?
            && common != self.common_folder
        {
            return Err(CaptureStepError::CheckoutMismatch);
        }
        Ok(())
    }

    /// Where the capture's git calls run: `git` for the project at `place`, in this checkout.
    pub(crate) fn checkout<'checkout>(
        &'checkout self,
        git: &'checkout GitRunner,
        place: Option<&'checkout Place>,
    ) -> SnapshotCheckout<'checkout> {
        SnapshotCheckout {
            git,
            place,
            root: &self.root,
            capture_folder: &self.capture_folder,
        }
    }
}

/// Why a capture's start did not hold the checkout.
#[derive(Debug)]
pub(crate) enum CaptureStartFailure {
    /// The git lacks a feature this capture needs, already reported once for its place.
    BelowFloor,
    /// A step of the start failed.
    Failed(CaptureStep, CaptureStepError),
}

/// Checks the git for the project at `place` against the features the capture needs, checks the
/// supplied checkout against the live tree, finds whether it is sparse, takes its lock in
/// `checkout_lock` and opens, or makes, its capture folder for the mount lineage
/// through `packing`, in that order, so nothing is written before every check passes; a folder it
/// makes is recorded in `packing` as made. Fails with `BelowFloor` when the git lacks a feature,
/// reporting it once per place and feature through `floor_reports`, and with the failed step
/// otherwise.
pub(crate) async fn hold_checkout<'lock>(
    git: &GitRunner,
    place: Option<&Place>,
    checkout_lock: &'lock KeyedLock<PathBuf>,
    packing: &CapturePacking,
    floor_reports: &GitFloorReports,
    input: &CheckoutCaptureInput,
) -> Result<HeldCheckout<'lock>, CaptureStartFailure> {
    use CaptureStep as Step;

    check_git_feature(git, place, floor_reports, GitFeature::CoreFsync).await?;
    let root = input.source.checkout_root.clone();
    let common = input
        .source
        .verify(git, place)
        .await
        .map_err(|failure| CaptureStartFailure::Failed(Step::VerifyCheckoutRoot, failure))?;
    let is_sparse_root = !input.source.is_plain()
        && detect_sparse_root(git, place, &root)
            .await
            .map_err(|failure| CaptureStartFailure::Failed(Step::DetectSparseRoot, failure))?;
    if is_sparse_root {
        check_git_feature(
            git,
            place,
            floor_reports,
            GitFeature::SparseCheckoutCheckRules,
        )
        .await?;
    }
    let checkout_key = canonical_folder_path(&root).await.map_err(|failure| {
        CaptureStartFailure::Failed(
            Step::VerifyCheckoutRoot,
            CaptureStepError::CheckoutUnresolved(failure),
        )
    })?;
    let hold = checkout_lock.acquire(checkout_key).await;
    let current = input
        .source
        .verify(git, place)
        .await
        .map_err(|failure| CaptureStartFailure::Failed(Step::VerifyCheckoutRoot, failure))?;
    if current != common {
        return Err(CaptureStartFailure::Failed(
            Step::VerifyCheckoutRoot,
            CaptureStepError::CheckoutMismatch,
        ));
    }
    let git_common_folder =
        common.unwrap_or_else(|| plain_capture_folder(&input.owner_folder, input.lineage_id));
    let capture_folder = CaptureFolder::open_or_create(
        git,
        place,
        packing,
        &input.owner_folder,
        &git_common_folder,
        input.lineage_id,
    )
    .await
    .map_err(|failure| CaptureStartFailure::Failed(Step::OpenCaptureFolder, failure.into()))?;
    if capture_folder.is_made_in_this_run() {
        packing.record_made_folder(capture_folder.folder());
    }
    Ok(HeldCheckout {
        root,
        common_folder: git_common_folder,
        capture_folder,
        is_sparse_root,
        hold,
    })
}

// Refuses a git at `place` that lacks `feature`, reporting it once; an unreadable version fails the
// floor step with its error.
async fn check_git_feature(
    git: &GitRunner,
    place: Option<&Place>,
    floor_reports: &GitFloorReports,
    feature: GitFeature,
) -> Result<(), CaptureStartFailure> {
    match git.version(place, feature).await {
        Ok(version) if version.has(feature) => Ok(()),
        Ok(version) => {
            floor_reports.report_once(place, version, feature);
            Err(CaptureStartFailure::BelowFloor)
        }
        Err(failure) => Err(CaptureStartFailure::Failed(
            CaptureStep::GitFloor,
            failure.into(),
        )),
    }
}

/// The top level holding `execution_root`, symlinks resolved. Fails if Git or resolution fails.
pub(crate) async fn read_live_top_level(
    git: &GitRunner,
    place: Option<&Place>,
    execution_root: &Path,
) -> Result<PathBuf, CaptureStepError> {
    let call = GitCall::read(in_folder(execution_root, &["rev-parse", "--show-toplevel"]));
    let output = git.run(place, call).await?;
    let top_level =
        path_from_program_output(strip_line_end(output.stdout)).map_err(GitError::PathText)?;
    resolve_symlinks(top_level).await
}

/// Resolves all symlinks on the blocking pool or reports an unreadable checkout.
pub(super) async fn resolve_symlinks(path: PathBuf) -> Result<PathBuf, CaptureStepError> {
    joined(tokio::task::spawn_blocking(move || real_path(&path)).await)
        .map_err(CaptureStepError::CheckoutUnresolved)
}
