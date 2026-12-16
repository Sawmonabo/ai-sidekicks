//! The read of the snapshot refs one run has in its owner's capture folder, which the start reads
//! to tell a turn end the last run captured from one it did not.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use crate::git::turn_snapshot::capture::CAPTURE_TIME_TRAILER;
use sidekicks_contracts::git::local::WorkflowRunSnapshotPoint;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::git::diff::{self, DiffError, FilePatch};
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture_folder::{
    CaptureFolder, git_folder_argument, in_git_folder,
};
use crate::git::turn_snapshot::refs::{
    RunSnapshotPoint, USE_REPLACE_REFS_PIN, build_run_snapshot_ref_prefix, build_snapshot_ref,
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

/// One run's files with the interval the step attribution covers.
pub struct WorkflowDiff {
    /// The earlier capture.
    pub from: WireInstant,
    /// The later capture.
    pub through: WireInstant,
    /// The net changes between those captures.
    pub patches: Vec<FilePatch>,
}

/// Why a workflow comparison could not be assembled.
#[derive(Debug, thiserror::Error)]
pub enum RunDiffError {
    /// The owner or its folder could not be read.
    #[error(transparent)]
    Context(#[from] RunSnapshotRefsError),
    /// This workflow has no available snapshots.
    #[error("The workflow's snapshots are unavailable")]
    Missing,
    /// The two commits could not be compared.
    #[error(transparent)]
    Diff(#[from] DiffError),
}

impl TurnSnapshotService {
    /// Compares two points of one workflow in its own repository, including borrowed objects.
    pub async fn read_workflow_diff(
        &self,
        place: Option<&Place>,
        owner_folder: &Path,
        workflow_run_id: WorkflowRunId,
        from: WorkflowRunSnapshotPoint,
        to: WorkflowRunSnapshotPoint,
    ) -> Result<WorkflowDiff, RunDiffError> {
        let folder = self
            .run_folder(place, RunContextKey::from(workflow_run_id), owner_folder)
            .await?
            .ok_or(RunDiffError::Missing)?;
        let point_ref = |point| {
            build_snapshot_ref(&RunSnapshotPoint::WorkflowRun {
                workflow_run_id,
                point,
            })
        };
        let start = point_ref(from);
        let end = point_ref(to);
        let mut times = Vec::new();
        let read = in_git_folder(
            folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &[
                "show",
                "-s",
                "--no-walk=unsorted",
                "--format=%B",
                &start,
                &end,
                "--",
            ],
        );
        let messages = self
            .recorder
            .git
            .run(place, GitCall::read(read))
            .await
            .map_err(DiffError::from)?;
        for line in std::str::from_utf8(&messages.stdout)
            .map_err(DiffError::from)?
            .lines()
        {
            if let Some(instant) = line.strip_prefix(CAPTURE_TIME_TRAILER) {
                times.push(
                    instant
                        .parse::<jiff::Timestamp>()
                        .ok()
                        .and_then(WireInstant::from_timestamp)
                        .ok_or(RunDiffError::Missing)?,
                );
            }
        }
        let from = times.first().ok_or(RunDiffError::Missing)?.clone();
        let through = times.pop().ok_or(RunDiffError::Missing)?;
        let mut arguments = in_git_folder(folder.folder(), &[&USE_REPLACE_REFS_PIN], diff::OPTIONS);
        arguments.extend([start, end, String::from("--")].map(std::ffi::OsString::from));
        let mut call = GitCall::read(arguments);
        for (key, value) in folder.write_environment() {
            call = call.with_environment(key, value);
        }
        let result = self
            .recorder
            .git
            .run(place, call)
            .await
            .map_err(DiffError::from)?;
        Ok(WorkflowDiff {
            from,
            through,
            patches: diff::files(&result.stdout)?,
        })
    }
    /// The capture folder of a run, accounting for a move since its context was written.
    pub(super) async fn run_folder(
        &self,
        place: Option<&Place>,
        run_key: RunContextKey,
        owner_folder: &Path,
    ) -> Result<Option<CaptureFolder>, RunSnapshotRefsError> {
        let row = self
            .reads
            .read(ReadLength::Short, move |reader| {
                read_run_context(reader, run_key)
            })
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        self.recorder
            .packing
            .existing(
                place,
                owner_folder,
                &row.common_folder(owner_folder),
                row.lineage_id,
            )
            .await
            .map_err(RunSnapshotRefsError::CaptureFolder)
    }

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
        let none = || RunSnapshotRefs(HashSet::new());
        let Some(capture_folder) = self.run_folder(place, run_key, owner_folder).await? else {
            return Ok(none());
        };
        let ref_prefix = build_run_snapshot_ref_prefix(run_key);
        let listing_call = GitCall::read([
            git_folder_argument(capture_folder.folder()),
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            ref_prefix.as_str().into(),
        ]);
        let listing = match self.recorder.git.run(place, listing_call).await {
            Ok(listing) => listing,
            // A folder removed since it was opened holds no ref; one stat on this failure path
            // decides, never git's message.
            Err(failure) => {
                if is_path_provably_absent(&self.recorder.git, place, capture_folder.folder()).await
                {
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
