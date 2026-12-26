//! Verify the session's first checkout and its binding on the disk that owns it.

use std::io;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;

use super::TurnSnapshotCaptureOutcome;
use crate::git::process::GitCall;
use crate::git::turn_snapshot::capture::{CheckoutCaptureInput, TURN_SNAPSHOT_SUBJECT};
use crate::git::turn_snapshot::capture_folder::{
    CaptureFolder, in_git_folder, plain_capture_folder,
};
use crate::git::turn_snapshot::capture_steps::{CaptureStepError, SnapshotCheckout};
use crate::git::turn_snapshot::command_capture::CommandCaptureService;
use crate::git::turn_snapshot::refs::{USE_REPLACE_REFS_PIN, build_session_start_ref};
use crate::git::turn_snapshot::repack::CapturedCommit;

impl SnapshotCheckout<'_> {
    // A failed ref rename can leave an earlier log entry. The latest
    // successful creator must match both the ref and this admission.
    pub(super) async fn matches_binding(
        &self,
        snapshot_ref: &str,
        commit: &GitObjectId,
        binding: &Sha256Hex,
    ) -> Result<bool, CaptureStepError> {
        let call = GitCall::read(in_git_folder(
            self.capture_folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &[
                "log",
                "--walk-reflogs",
                "--max-count=1",
                "--no-color",
                "--no-show-signature",
                "--no-notes",
                "--no-decorate",
                "--format=tformat:%H%x00%gs",
                snapshot_ref,
                "--",
            ],
        ));
        let answer = self.git.run(self.place, call).await?;
        Ok(answer.stdout == format!("{}\0{}\n", commit.as_str(), binding.as_str()).as_bytes())
    }
}

impl CommandCaptureService {
    /// Records the first files of this session and lineage before any copy or provider run.
    /// Returns false if the existing start belongs to another checkout.
    pub(crate) async fn capture_session_start(
        &self,
        place: Option<&Place>,
        checkout: &CheckoutCaptureInput,
    ) -> io::Result<(io::Result<bool>, Option<CapturedCommit>)> {
        let snapshot_ref = build_session_start_ref();
        let owner = &checkout.owner_folder;
        let lineage = checkout.lineage_id;
        let repository = match checkout.source.common() {
            Some(folder) => folder.to_path_buf(),
            None if checkout.source.is_plain() => plain_capture_folder(owner, lineage),
            None => crate::git::process::read_git_common_folder(
                &self.git,
                place,
                &checkout.source.execution_root,
                None,
            )
            .await
            .map_err(io::Error::other)?,
        };
        let matches = async |store: &CaptureFolder| {
            let tree = SnapshotCheckout {
                git: &self.git,
                place,
                root: &checkout.source.checkout_root,
                capture_folder: store,
            };
            let Some(commit) = tree.read_ref_if_present(&snapshot_ref).await? else {
                return Ok::<_, CaptureStepError>(None);
            };
            let binding = checkout
                .source
                .snapshot_binding(lineage)
                .ok_or(CaptureStepError::CheckoutMismatch)?;
            tree.matches_binding(&snapshot_ref, &commit, &binding)
                .await
                .map(Some)
        };
        // An occupied name belongs to someone else. Only the writer can
        // retire it and choose a fresh name. Never read the occupant's ref.
        let existing =
            match CaptureFolder::open_existing(&self.packing, owner, &repository, lineage).await {
                Ok(folder) => folder,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                Err(error) => return Err(error),
            };
        if let Some(store) = existing
            && let Some(bound) = matches(&store).await.map_err(io::Error::other)?
        {
            return Ok((Ok(bound), None));
        }
        let written = self
            .write_snapshot(
                place,
                checkout,
                None,
                snapshot_ref.clone(),
                TURN_SNAPSHOT_SUBJECT,
            )
            .await;
        let bound = async {
            match written.outcome {
                TurnSnapshotCaptureOutcome::Captured { .. }
                | TurnSnapshotCaptureOutcome::AlreadyCaptured { .. } => {
                    let store =
                        CaptureFolder::open_existing(&self.packing, owner, &repository, lineage)
                            .await?
                            .ok_or(io::ErrorKind::NotFound)?;
                    matches(&store)
                        .await
                        .map_err(io::Error::other)?
                        .ok_or_else(|| io::ErrorKind::NotFound.into())
                }
                TurnSnapshotCaptureOutcome::Failed { cause, .. } => Err(io::Error::other(cause)),
            }
        }
        .await;
        // A ref can be published even if rereading its binding fails. Hand
        // its pack to the admitted owner before the caller sees the error.
        Ok((bound, written.pack.map(|pack| pack.captured)))
    }
}
