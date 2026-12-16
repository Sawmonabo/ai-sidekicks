//! A provider can finish work that never reached the local log. Compare a fresh capture made
//! with the same rules to the last turn both sides recorded. No new ref or checkout edit results.

use std::collections::HashSet;
use std::path::PathBuf;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::path_from_program_output;

use super::{TurnSnapshotCaptureInput, TurnSnapshotService, release, snapshot_subject};
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture::{
    LEFT_OUT_PATHS_TRAILER, SKIPPED_EMBEDDED_REPOSITORIES_TRAILER, SPARSE_BOUNDARY_PATHS_TRAILER,
};
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, in_git_folder};
use crate::git::turn_snapshot::command_capture::{TreeChange, read_tree_changes};
use crate::git::turn_snapshot::refs::{
    USE_REPLACE_REFS_PIN, build_session_start_ref, build_snapshot_ref,
};
use crate::git::turn_snapshot::repack::CapturedCommit;

/// File changes after a turn, with the object store holding their original bytes.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct TurnChanges {
    /// The checkout's real root for resolving tree paths.
    pub root: PathBuf,
    /// The capture folder from which changed files can be read in batches.
    pub objects: CapturedCommit,
    /// Differences in checkout order.
    pub changes: Vec<TreeChange>,
    /// Paths excluded at either capture, which may never be replaced or removed.
    pub excluded: HashSet<PathBuf>,
    /// A changed base prevents the restore from reversing new commits.
    pub branch_moved: bool,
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

struct Snapshot {
    tree: GitObjectId,
    parent: Option<GitObjectId>,
}

impl TurnSnapshotService {
    /// Compares the checkout to the saved turn at `input.point`. Both sets of exclusions
    /// are retained so a path lacking either side's evidence cannot be removed.
    pub async fn read_turn_changes(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
        from_session_start: bool,
    ) -> Result<TurnChanges, TurnChangesError> {
        if let Some(distribution) = crate::wsl::distribution_place(place) {
            return Ok(self
                .recorder
                .request_capture(
                    distribution,
                    &input.checkout,
                    crate::git::turn_snapshot::distribution::Capture::Compare(
                        input.point,
                        from_session_start,
                    ),
                )
                .await?);
        }
        self.recorder
            .read_turn_changes(place, input, from_session_start)
            .await
    }
}

impl super::CommandCaptureService {
    /// Compares the current checkout on the filesystem where its snapshots were written.
    pub(in crate::git::turn_snapshot) async fn read_turn_changes(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
        from_session_start: bool,
    ) -> Result<TurnChanges, TurnChangesError> {
        let run_key = Some(input.point.run_key());
        let snapshot_ref = if from_session_start {
            build_session_start_ref()
        } else {
            build_snapshot_ref(&input.point)
        };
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
        let root = held.root.clone();
        let objects = release(
            held,
            current.snapshot_commit,
            current.tree,
            current.base_commit,
        );
        let folder = objects.capture_folder();
        let mut excluded = HashSet::new();
        let before = self
            .snapshot(place, folder, &snapshot_ref, &mut excluded)
            .await?;
        let after = self
            .snapshot(place, folder, objects.commit().as_str(), &mut excluded)
            .await?;
        let changes = read_tree_changes(&self.git, place, &root, folder, &before.tree, &after.tree)
            .await
            .map_err(|error| TurnChangesError::Compare(error.to_string()))?;
        Ok(TurnChanges {
            root,
            objects,
            changes,
            excluded,
            branch_moved: before.parent != after.parent,
        })
    }

    async fn snapshot(
        &self,
        place: Option<&Place>,
        folder: &CaptureFolder,
        revision: &str,
        excluded: &mut HashSet<PathBuf>,
    ) -> Result<Snapshot, TurnChangesError> {
        let call = GitCall::read(in_git_folder(
            folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &["show", "-s", "--format=%T%n%P%n%B", revision, "--"],
        ));
        let answer = self.git.run(place, call).await?;
        let text = std::str::from_utf8(&answer.stdout)?;
        let mut lines = text.lines();
        let tree = lines
            .next()
            .and_then(|line| GitObjectId::new(line.to_owned()))
            .ok_or(TurnChangesError::Invalid)?;
        let parent = match lines.next() {
            Some("") => None,
            Some(line) => Some(GitObjectId::new(line.to_owned()).ok_or(TurnChangesError::Invalid)?),
            None => return Err(TurnChangesError::Invalid),
        };
        for line in lines {
            if let Some(paths) = line.strip_prefix(SKIPPED_EMBEDDED_REPOSITORIES_TRAILER) {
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
        Ok(Snapshot { tree, parent })
    }
}
