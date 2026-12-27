//! A provider can finish work that never reached the local log. Compare a fresh capture made
//! with the same rules to the last turn both sides recorded. No new ref or checkout edit results.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::path_from_program_output;

use super::{TurnSnapshotCaptureInput, TurnSnapshotService, release, snapshot_subject};
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture::{
    LEFT_OUT_PATHS_TRAILER, SKIPPED_EMBEDDED_REPOSITORIES_TRAILER, SPARSE_BOUNDARY_PATHS_TRAILER,
};
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::command_capture::evidence::{EVIDENCE_TRAILER, FileEvidence};
use crate::git::turn_snapshot::command_capture::{TreeChange, read_tree_changes};
use crate::git::turn_snapshot::held_checkout::hold_checkout;
use crate::git::turn_snapshot::refs::{
    USE_REPLACE_REFS_PIN, build_session_start_ref, build_snapshot_ref,
};
use crate::git::turn_snapshot::repack::CapturedCommit;

/// Which two trees must agree with the user's selection.
#[derive(serde::Serialize, serde::Deserialize)]
pub enum TurnComparison {
    /// Compare the session start to the current checkout.
    Start,
    /// Compare a turn end to the current checkout.
    Recovery,
    /// Compare a turn end to the commit used to create a fork.
    Fork(GitObjectId),
}

/// File changes after a turn, with the object store holding their original bytes.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct TurnChanges {
    /// The raw file facts at the saved turn and at this comparison.
    pub before: FileEvidence,
    /// Live facts for recovery. A fork checks the new checkout separately.
    pub evidence: Option<FileEvidence>,
    /// Files changed by intervening commits on the way to the fork base.
    pub committed: Vec<PathBuf>,
    /// The checkout's real root for resolving tree paths.
    pub root: PathBuf,
    /// The capture folder from which changed files can be read in batches.
    pub objects: CapturedCommit,
    /// Differences in checkout order.
    pub changes: Vec<TreeChange>,
    /// Paths excluded at either capture. Keep the checkout's exact spellings in transit.
    pub excluded: Vec<PathBuf>,
    /// A changed base prevents the restore from reversing new commits.
    pub branch_moved: bool,
    /// Some file facts needed for the fork were not available.
    pub incomplete_anchor: bool,
    /// Projected creation mode for equal files left out of a fork plan.
    pub omitted_mode: Option<u32>,
}

/// Why a previously captured turn could not be compared safely.
#[derive(Debug, thiserror::Error)]
pub enum TurnChangesError {
    /// The checkout snapshot or the comparison failed.
    #[error("Unable to compare the last turn's files · {0}")]
    Compare(String),
    /// A snapshot could not be read.
    #[error(transparent)]
    Git(#[from] GitError),
    /// A path in a snapshot cannot be read on this machine.
    #[error(transparent)]
    Path(#[from] std::io::Error),
    /// A snapshot's exclusions could not be read.
    #[error(transparent)]
    Trailer(#[from] serde_json::Error),
    /// The captured commit's metadata is not valid UTF-8.
    #[error("Unreadable snapshot metadata: {0}")]
    Encoding(#[from] std::str::Utf8Error),
    /// A byte stored in the exclusion list is out of range.
    #[error("Invalid excluded path in snapshot: {0}")]
    Exclusion(#[from] std::char::TryFromCharError),
    /// The captured object does not have the expected tree and parent.
    #[error("The turn snapshot is unreadable")]
    Invalid,
}

/// The verified turn evidence and its Git objects.
pub(super) struct Snapshot {
    evidence: FileEvidence,
    /// Commit to publish in the new owner when copying.
    pub(super) commit: GitObjectId,
    tree: GitObjectId,
    /// Existing repository base of the capture, if any.
    pub(super) parent: Option<GitObjectId>,
}

impl TurnSnapshotService {
    /// Compares the checkout to the saved turn at `input.point`. Both sets of exclusions
    /// are retained so a path lacking either side's evidence cannot be removed.
    pub async fn read_turn_changes(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
        comparison: TurnComparison,
    ) -> Result<TurnChanges, TurnChangesError> {
        if let Some(distribution) = crate::wsl::distribution_place(place) {
            return Ok(self
                .recorder
                .request_capture(
                    distribution,
                    &input.checkout,
                    crate::git::turn_snapshot::distribution::Capture::Compare(
                        input.point,
                        comparison,
                    ),
                )
                .await?);
        }
        self.recorder
            .read_turn_changes(place, input, comparison)
            .await
    }
}

impl super::CommandCaptureService {
    /// Compares the current checkout on the filesystem where its snapshots were written.
    pub(in crate::git::turn_snapshot) async fn read_turn_changes(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
        comparison: TurnComparison,
    ) -> Result<TurnChanges, TurnChangesError> {
        let run_key = Some(input.point.run_key());
        let snapshot_ref = if matches!(comparison, TurnComparison::Start) {
            build_session_start_ref()
        } else {
            build_snapshot_ref(&input.point)
        };
        // Forks only read immutable objects. Never stage the parent's
        // present work, invoke its filters or create a comparison commit.
        let (held, current) = if matches!(comparison, TurnComparison::Fork(_)) {
            let held = hold_checkout(
                &self.git,
                place,
                &self.checkout_lock,
                &self.packing,
                &self.floor_reports,
                &input.checkout,
            )
            .await
            .map_err(|error| TurnChangesError::Compare(format!("{error:?}")))?;
            (held, None)
        } else {
            let (held, current) = self
                .hold_and_commit(
                    place,
                    run_key,
                    None,
                    snapshot_subject(&input.point),
                    &input.checkout,
                )
                .await
                .map_err(|(_, cause)| TurnChangesError::Compare(cause))?;
            current.warn_skipped(run_key, None);
            (held, Some(current))
        };
        let root = held.root.clone();
        let folder = &held.capture_folder;
        let mut excluded = HashSet::new();
        let before = self
            .snapshot(place, folder, &root, &snapshot_ref, &mut excluded)
            .await?;
        // Read the exact creation record, including its commit ID. The
        // checkout selected for this comparison may have been rebound since
        // the original turn even if the run, branch and HEAD still match.
        let binding = input
            .checkout
            .source
            .snapshot_binding(input.checkout.lineage_id)
            .ok_or(TurnChangesError::Invalid)?;
        let checkout = held.checkout(&self.git, place);
        if !checkout
            .matches_binding(&snapshot_ref, &before.commit, &binding)
            .await
            .map_err(|error| TurnChangesError::Compare(error.to_string()))?
        {
            return Err(TurnChangesError::Compare(
                "The saved files belong to a different checkout".into(),
            ));
        }
        let mut committed = Vec::new();
        let (target, evidence, branch_moved) = match (&comparison, &current) {
            (TurnComparison::Fork(head), None) => {
                let parent = before.parent.as_ref().ok_or(TurnChangesError::Invalid)?;
                if head != parent {
                    committed = read_tree_changes(&self.git, place, &root, folder, parent, head)
                        .await
                        .map_err(|error| TurnChangesError::Compare(error.to_string()))?
                        .into_iter()
                        .map(|change| change.path().to_owned())
                        .collect();
                }
                (head.clone(), None, false)
            }
            (_, Some(current)) => {
                let after = self
                    .snapshot(
                        place,
                        folder,
                        &root,
                        current.snapshot_commit.as_str(),
                        &mut excluded,
                    )
                    .await?;
                (
                    after.tree,
                    Some(after.evidence),
                    before.parent != after.parent,
                )
            }
            _ => return Err(TurnChangesError::Invalid),
        };
        if excluded
            .iter()
            .any(|path| !crate::git::is_checkout_path(path))
        {
            return Err(TurnChangesError::Invalid);
        }
        let saved = (&before.tree, &before.evidence);
        let (changes, incomplete_anchor, omitted_mode) = match &evidence {
            Some(live) => checkout
                .file_changes(saved, (&target, live))
                .await
                .map(|changes| (changes, false, None)),
            None => {
                checkout
                    .fork_changes(saved, &target, &input.checkout.source.execution_root)
                    .await
            }
        }
        .map_err(|error| TurnChangesError::Compare(error.to_string()))?;
        held.recheck(&self.git, place, &input.checkout)
            .await
            .map_err(|error| TurnChangesError::Compare(error.to_string()))?;
        let objects = match current {
            Some(current) => release(
                held,
                current.snapshot_commit,
                current.tree,
                current.base_commit,
            ),
            None => release(held, before.commit, before.tree, before.parent),
        };
        Ok(TurnChanges {
            before: before.evidence,
            evidence,
            committed,
            root,
            objects,
            changes,
            excluded: excluded.into_iter().collect(),
            branch_moved,
            incomplete_anchor,
            omitted_mode,
        })
    }

    /// Resolve one captured revision and decode its saved evidence and exclusions.
    pub(super) async fn snapshot(
        &self,
        place: Option<&Place>,
        folder: &CaptureFolder,
        root: &Path,
        revision: &str,
        excluded: &mut HashSet<PathBuf>,
    ) -> Result<Snapshot, TurnChangesError> {
        let call = GitCall::read(in_git_folder(
            folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &["show", "-s", "--format=%H%n%T%n%P%n%B", revision, "--"],
        ));
        let answer = self.git.run(place, call).await?;
        let text = std::str::from_utf8(&answer.stdout)?;
        let mut lines = text.lines();
        let mut id = || {
            lines
                .next()
                .and_then(|line| GitObjectId::new(line.to_owned()))
                .ok_or(TurnChangesError::Invalid)
        };
        let commit = id()?;
        let tree = id()?;
        let parent = match lines.next() {
            Some("") => None,
            Some(line) => Some(GitObjectId::new(line.to_owned()).ok_or(TurnChangesError::Invalid)?),
            None => return Err(TurnChangesError::Invalid),
        };
        let mut evidence = None;
        for line in lines {
            if let Some(saved) = line.strip_prefix(EVIDENCE_TRAILER) {
                if evidence.is_some() {
                    return Err(TurnChangesError::Invalid);
                }
                evidence = Some(FileEvidence::from_trailer(root, saved)?);
            } else if let Some(paths) = line.strip_prefix(SKIPPED_EMBEDDED_REPOSITORIES_TRAILER) {
                excluded.extend(serde_json::from_str::<Vec<PathBuf>>(paths)?);
            } else if let Some(paths) = line
                .strip_prefix(LEFT_OUT_PATHS_TRAILER)
                .or_else(|| line.strip_prefix(SPARSE_BOUNDARY_PATHS_TRAILER))
            {
                for path in serde_json::from_str::<Vec<String>>(paths)? {
                    let bytes = path
                        .chars()
                        .map(u8::try_from)
                        .collect::<Result<Vec<_>, _>>()?;
                    excluded.insert(path_from_program_output(bytes)?);
                }
            }
        }
        Ok(Snapshot {
            commit,
            tree,
            parent,
            evidence: evidence.ok_or(TurnChangesError::Invalid)?,
        })
    }
}
