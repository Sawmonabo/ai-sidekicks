//! The read of the snapshot refs one run has in its owner's capture folder, which the start reads
//! to tell a turn end the last run captured from one it did not.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use sidekicks_contracts::place::Place;
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture_folder::{CaptureFolder, git_folder_argument};
use crate::git::turn_snapshot::refs::{
    RunSnapshotPoint, build_run_snapshot_ref_prefix, build_snapshot_ref,
};
use crate::git::turn_snapshot::retention::{
    RunContextKey, is_path_provably_absent, parse_snapshot_ref_listing,
};
use crate::git::turn_snapshot::service::TurnSnapshotService;
use crate::git::turn_snapshot::service::prune::{RunContextReadError, read_run_context};

/// The snapshot refs one run has in its owner's capture folder.
#[derive(Debug)]
pub struct RunSnapshotRefs(HashSet<String>);

impl RunSnapshotRefs {
    /// Whether the snapshot at `point`, one of the run's, has its ref.
    pub fn holds(&self, point: &RunSnapshotPoint) -> bool {
        self.0.contains(&build_snapshot_ref(point))
    }
}

/// Why a run's snapshot refs could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RunSnapshotRefsError {
    /// The run's context row could not be read.
    #[error(transparent)]
    ContextRead(#[from] RunContextReadError),
    /// The capture folder could not be reached, or a carry it waits on could not be made.
    #[error("the capture folder could not be reached")]
    CaptureFolder(#[source] io::Error),
    /// git could not list the run's refs in a folder that is there.
    #[error(transparent)]
    Git(#[from] GitError),
}

impl TurnSnapshotService {
    /// The snapshot refs the run `run_key` has in the capture folder of the owner whose folder is
    /// `owner_folder`, opened by the run's mount lineage and the common git folder its context row
    /// records, as the prune opens it, running git for the project at `place`; none for a run with
    /// no context row or a folder no capture made. Fails when the row, the folder or its listing
    /// cannot be read, a folder held by a carry that could not be made among them.
    pub async fn read_run_snapshot_refs(
        &self,
        place: Option<&Place>,
        run_key: RunContextKey,
        owner_folder: &Path,
    ) -> Result<RunSnapshotRefs, RunSnapshotRefsError> {
        let row = self
            .reads
            .read(ReadLength::Short, move |reader| {
                read_run_context(reader, run_key)
            })
            .await?;
        let none = || RunSnapshotRefs(HashSet::new());
        let Some(row) = row else {
            return Ok(none());
        };
        let common_folder = row.common_folder(owner_folder);
        let opening = CaptureFolder::open_existing(
            &self.packing,
            owner_folder,
            &common_folder,
            row.lineage_id,
        );
        let Some(capture_folder) = opening.await.map_err(RunSnapshotRefsError::CaptureFolder)?
        else {
            return Ok(none());
        };
        let ref_prefix = build_run_snapshot_ref_prefix(run_key);
        let listing_call = GitCall::read([
            git_folder_argument(capture_folder.folder()),
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            ref_prefix.as_str().into(),
        ]);
        let listing = match self.git.run(place, listing_call).await {
            Ok(listing) => listing,
            // A folder removed since it was opened holds no ref; one stat on this failure path
            // decides, never git's message.
            Err(failure) => {
                if is_path_provably_absent(capture_folder.folder()).await {
                    return Ok(none());
                }
                return Err(failure.into());
            }
        };
        Ok(RunSnapshotRefs(
            parse_snapshot_ref_listing(&listing.stdout, &ref_prefix)
                .into_iter()
                .map(|entry| entry.snapshot_ref)
                .collect(),
        ))
    }
}
