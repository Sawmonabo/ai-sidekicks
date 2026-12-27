//! The read of the snapshot refs one run has in its owner's capture folder, which the start reads
//! to tell a turn end the last run captured from one it did not.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use sidekicks_contracts::git::local::WorkflowRunSnapshotPoint;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::{
    GitObjectId, ProjectFileGapReadRequest, ProjectFileReadResponse, ProjectFileSide,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::git::cat_file::{CatFileAnswerError, read_commit_refs};
use crate::git::diff::catalog::{FileStream, stream};
use crate::git::diff::document::picture::{Picture, read_blob};
use crate::git::diff::document::{Document, Repository};
use crate::git::diff::{self, DiffError};
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture::CAPTURE_TIME_TRAILER;
use crate::git::turn_snapshot::capture_folder::{
    CaptureFolder, git_folder_argument, in_git_folder,
};
use crate::git::turn_snapshot::refs::{
    RunSnapshotPoint, USE_REPLACE_REFS_PIN, build_run_snapshot_ref_prefix, build_snapshot_ref,
};
use crate::git::turn_snapshot::retention::{RunContextKey, parse_snapshot_ref_listing};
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
    /// Git could not list the run's refs in the opened folder.
    #[error(transparent)]
    Git(#[from] GitError),
}

/// One run's files with the interval the step attribution covers.
pub struct WorkflowDiff {
    /// The exact commit supplying the displayed post-images.
    pub head: GitObjectId,
    /// The earlier capture.
    pub from: WireInstant,
    /// The later capture.
    pub through: WireInstant,
    /// The net changes between those captures.
    pub patches: FileStream,
}

/// Why a workflow comparison could not be assembled.
#[derive(Debug, thiserror::Error)]
pub enum RunDiffError {
    /// Git returned malformed snapshot names.
    #[error(transparent)]
    Ref(#[from] CatFileAnswerError),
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
    /// Read the admitted comparison's blob from this run's own capture folder.
    /// A missing run, a moved folder or an incomplete transfer fails the read.
    pub async fn workflow_picture(
        &self,
        place: Option<&Place>,
        owner_folder: &Path,
        run: WorkflowRunId,
        blob: &GitObjectId,
    ) -> Result<Picture, RunDiffError> {
        let folder = self
            .run_folder(place, RunContextKey::from(run), owner_folder)
            .await?
            .ok_or(RunDiffError::Missing)?;
        Ok(read_blob(
            &self.recorder.git,
            place,
            Repository::Workflow(Box::new(folder)),
            blob,
        )
        .await?)
    }

    /// Reopen only the capture that supplied this run's comparison. A missing or moved
    /// point is stale. Other Git, storage and transport failures propagate.
    pub async fn read_workflow_gap(
        &self,
        place: Option<&Place>,
        owner_folder: &Path,
        file: ProjectFileGapReadRequest,
    ) -> Result<ProjectFileReadResponse, RunDiffError> {
        let ProjectFileSide::WorkflowRun {
            workflow_run_id,
            point,
            commit_id,
        } = &file.gap.side
        else {
            return Ok(ProjectFileReadResponse::Stale {});
        };
        let Some(folder) = self
            .run_folder(place, RunContextKey::from(*workflow_run_id), owner_folder)
            .await?
        else {
            return Ok(ProjectFileReadResponse::Stale {});
        };
        let [selected] = self
            .workflow_commits(place, &folder, *workflow_run_id, [*point])
            .await?;
        if selected.as_ref() != Some(commit_id) {
            return Ok(ProjectFileReadResponse::Stale {});
        }
        Ok(
            Document::Gap(Repository::Workflow(Box::new(folder)), file.into())
                .read(&self.recorder.git, place, None)
                .await?,
        )
    }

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
        // Resolve both refs together. Attribution, patches and later context must use
        // those same commits even if another capture publishes a new point.
        let [Some(start), Some(end)] = self
            .workflow_commits(place, &folder, workflow_run_id, [from, to])
            .await?
        else {
            return Err(RunDiffError::Missing);
        };
        let mut times = Vec::new();
        let read = in_git_folder(
            folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &[
                "show",
                "-s",
                "--no-walk=unsorted",
                "--format=%B",
                start.as_str(),
                end.as_str(),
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
        let mut arguments = in_git_folder(folder.folder(), &[], diff::OPTIONS);
        arguments.extend([start.as_str(), end.as_str(), "--"].map(std::ffi::OsString::from));
        let mut call = GitCall::read(arguments);
        for (key, value) in folder.write_environment() {
            call = call.with_environment(key, value);
        }
        Ok(WorkflowDiff {
            head: end,
            from,
            through,
            patches: stream(
                self.recorder
                    .git
                    .spool(place, call)
                    .await
                    .map_err(DiffError::from)?,
            )
            .await?,
        })
    }

    async fn workflow_commits<const N: usize>(
        &self,
        place: Option<&Place>,
        folder: &CaptureFolder,
        workflow_run_id: WorkflowRunId,
        points: [WorkflowRunSnapshotPoint; N],
    ) -> Result<[Option<GitObjectId>; N], RunDiffError> {
        let names = points.map(|point| {
            build_snapshot_ref(&RunSnapshotPoint::WorkflowRun {
                workflow_run_id,
                point,
            })
        });
        let mut call = GitCall::read(in_git_folder(
            folder.folder(),
            &[&USE_REPLACE_REFS_PIN],
            &["cat-file", "--batch-check"],
        ))
        .with_input(format!("{}\n", names.join("\n")).into_bytes());
        for (key, value) in folder.write_environment() {
            call = call.with_environment(key, value);
        }
        let answer = self
            .recorder
            .git
            .run(place, call)
            .await
            .map_err(DiffError::from)?;
        Ok(read_commit_refs(
            &answer.stdout,
            names.each_ref().map(String::as_str),
        )?)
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
        let Some(capture_folder) = self.run_folder(place, run_key, owner_folder).await? else {
            return Ok(RunSnapshotRefs(HashSet::new()));
        };
        let ref_prefix = build_run_snapshot_ref_prefix(run_key);
        let listing_call = GitCall::read([
            git_folder_argument(capture_folder.folder()),
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            ref_prefix.as_str().into(),
        ]);
        // A move can rename the folder between opening it and listing
        // its refs. A failed listing leaves the run unchecked for retry.
        let listing = self.recorder.git.run(place, listing_call).await?;
        Ok(RunSnapshotRefs(
            parse_snapshot_ref_listing(&listing.stdout, &ref_prefix)
                .into_iter()
                .map(|entry| entry.snapshot_ref)
                .collect(),
        ))
    }
}
