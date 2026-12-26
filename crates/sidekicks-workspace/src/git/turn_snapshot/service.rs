//! The turn-snapshot service: at each of an agent run's turn ends and at each of a workflow run's
//! points it commits the project state of the checkout the run works in under
//! `refs/sidekicks/runs/<run>/epoch-<E>/` then `turn-<N>`, `start`, `pause-<N>` or `end`, in its
//! owner's capture folder, never in the repository's own `.git`; it deletes one run's refs when the
//! run is deleted, reads which refs a run has and lists an owner's snapshots. It also reads a
//! workflow run's checkout the same way with no ref, answering the tree, its commit and its base.
//! Nothing prunes by age, and a capture reads no database: the caller supplies the owner, the point
//! with its epoch, the checkout and the capture's instant.
//!
//! - A capture covers the whole checkout, never only a nested execution root, since `ls-files`
//!   lists only the folder it runs in; the supplied checkout is checked against the live tree
//!   first.
//! - A capture holds the checkout's lock, the one the run setup gate holds around a run's context
//!   write, so captures of one checkout run one at a time, whichever session's run asks, and never
//!   beside the gate's setup of it.
//! - A git that lacks a feature the capture calls captures nothing and writes nothing.
//! - A file over the size bound is left out of the tree and named in its trailer.
//! - Once captured, what the snapshot borrows from the repository is packed into the folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::Timestamp;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::{create_private_folder, remove_tree};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::random_hex::random_hex;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use super::distribution::Capture;
use crate::git::process::{GitCall, GitRunner};
use crate::git::turn_snapshot::capture::{
    CheckoutCaptureInput, EXCLUDE_PER_DIRECTORY_GITIGNORE, GitFloorReports, SparseListingPartition,
    TURN_SNAPSHOT_SUBJECT, WORKFLOW_RUN_SNAPSHOT_SUBJECT, split_nul_terminated_listing_bytes,
};
use crate::git::turn_snapshot::capture_folder::{
    CaptureFolder, in_git_folder, plain_capture_folder,
};
use crate::git::turn_snapshot::capture_steps::{
    CaptureStepError, SnapshotCheckout, at, index_lock_path, joined,
};
use crate::git::turn_snapshot::command_capture::{
    CommandCaptureService, capture_checkout, ignored_on_index,
};
use crate::git::turn_snapshot::diagnostics::{CaptureDiagnostic, CaptureStep};
use crate::git::turn_snapshot::held_checkout::{CaptureStartFailure, HeldCheckout, hold_checkout};
use crate::git::turn_snapshot::refs::{
    RunSnapshotPoint, USE_REPLACE_REFS_PIN, build_session_start_ref, build_snapshot_ref,
};
use crate::git::turn_snapshot::repack::{CapturePacking, CapturedCommit};
use crate::git::turn_snapshot::retention::RunContextKey;
use crate::wsl::distribution_place;

pub mod prune;
pub mod recovery;
pub mod run_refs;
#[cfg(test)]
pub(crate) mod test_support;

/// The random bytes in a scratch index's name, enough that two captures never meet.
pub(crate) const SCRATCH_INDEX_NAME_BYTES: usize = 16;

/// The cause a capture refused for an old git answers; the floor itself is logged once per place
/// and feature.
const GIT_BELOW_FLOOR_CAUSE: &str = "the daemon's git is older than this capture needs";

/// What one snapshot records, every field resolved by the caller.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct TurnSnapshotCaptureInput {
    /// The checkout captured and its owner, as the run's execution context records them; its
    /// `captured_at` is a turn's end for a turn and the instant the caller names for a workflow
    /// run's point.
    pub checkout: CheckoutCaptureInput,
    /// The point the snapshot is taken at, with its run, which names its ref.
    pub point: RunSnapshotPoint,
}

/// What one capture did. It never fails its caller: a failure is reported, not retried.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum TurnSnapshotCaptureOutcome {
    /// This call wrote the snapshot's ref.
    Captured {
        /// The ref written.
        snapshot_ref: String,
        /// The snapshot commit the ref names.
        snapshot_commit: GitObjectId,
        /// The one base resolved at the start: both the tree's base and the recorded parent;
        /// `None` in a repository with no commit yet, where the snapshot has no parent.
        base_commit: Option<GitObjectId>,
        /// The embedded repositories not recorded as gitlinks, in listing order, read as UTF-8
        /// with any other byte replaced, for the caller to record.
        skipped_embedded_repositories: Vec<String>,
    },
    /// The ref was already written, by a retry or a duplicate of the same point; the first write
    /// wins.
    AlreadyCaptured {
        /// The ref.
        snapshot_ref: String,
        /// The id read back off the ref, not the commit this call built; with another writer
        /// that has repository access it need not be one this service recorded.
        snapshot_commit: GitObjectId,
    },
    /// The capture did not complete; the failure goes to the service log too.
    Failed {
        /// The ref the snapshot would have been written to.
        snapshot_ref: String,
        /// The step that failed.
        failed_step: CaptureStep,
        /// The failure in one line, its causes after it, for the caller to record.
        cause: String,
    },
}

/// A snapshot whose ref is written, with the pack of what it borrows from the repository still
/// owed, so its caller acts on the ref before the pack's git work.
pub struct WrittenTurnSnapshot {
    /// What the capture did.
    pub outcome: TurnSnapshotCaptureOutcome,
    /// The pack still owed: `Some` exactly when this capture wrote the ref.
    pub pack: Option<SnapshotPack>,
}

/// One written snapshot's pack, run by [`SnapshotPack::run`].
pub struct SnapshotPack {
    packing: Arc<CapturePacking>,
    place: Option<Place>,
    pub(super) captured: CapturedCommit,
}

impl SnapshotPack {
    /// Packs what the snapshot borrows from the repository into its capture folder, running git
    /// for the project at its place. Never fails: a failure is logged and the capture kept for
    /// the folder's next fold or sweep to pack again.
    pub async fn run(self) {
        self.packing.pack(self.place.as_ref(), &self.captured).await;
    }
}

/// What one read of a workflow run's checkout did. It never fails its caller: a failure is
/// reported, not retried.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum CheckoutTreeOutcome {
    /// The checkout was read; no ref names it.
    Captured {
        /// The checkout's tree, the same for the same project state.
        tree: GitObjectId,
        /// The commit naming the tree, whose trailers name the files left out of it.
        snapshot_commit: GitObjectId,
        /// The repository's commit the tree stands on and the commit's parent, which a sweep keeps
        /// the tree readable past; `None` in a repository with no commit yet.
        base_commit: Option<GitObjectId>,
    },
    /// The read did not complete; the failure goes to the service log too.
    Failed {
        /// The step that failed.
        failed_step: CaptureStep,
        /// The failure in one line, its causes after it, for the caller to record.
        cause: String,
    },
}

// A run's capture committed in its capture folder, before any ref names it.
pub(super) struct CommittedCheckout {
    tree: GitObjectId,
    snapshot_commit: GitObjectId,
    // The one base resolved at the start: both the tree's base and the commit's parent.
    base_commit: Option<GitObjectId>,
    // The embedded repositories not recorded as gitlinks, in listing order, read as UTF-8 with any
    // other byte replaced.
    skipped_embedded_repositories: Vec<String>,
}

impl CommittedCheckout {
    // Logs the embedded repositories the capture left unrecorded, if any, with the ref it wrote.
    fn warn_skipped(&self, run_key: Option<RunContextKey>, snapshot_ref: Option<&str>) {
        if self.skipped_embedded_repositories.is_empty() {
            return;
        }
        CaptureDiagnostic::EmbeddedRepositoriesSkipped {
            run_key,
            snapshot_ref: snapshot_ref.map(str::to_owned),
            skipped_paths: self.skipped_embedded_repositories.clone(),
        }
        .warn();
    }
}

/// Owns the `refs/sidekicks/runs/` namespace of every capture folder and every git call that
/// writes into it. Keeps nothing between calls; the old gits it meets go in the daemon run's shared
/// record.
pub struct TurnSnapshotService {
    /// Database reads stay with the daemon even when the distribution owns the checkout.
    reads: Arc<DatabaseReadPool>,
    recorder: CommandCaptureService,
}

impl TurnSnapshotService {
    /// A service running `git`, reading run contexts through `reads`, holding a checkout in
    /// `checkout_lock`, the run setup gate's, while it captures it, packing each snapshot through
    /// `packing` and reporting an old git once through `floor_reports`, the daemon run's.
    pub fn new(
        git: GitRunner,
        reads: Arc<DatabaseReadPool>,
        checkout_lock: Arc<KeyedLock<PathBuf>>,
        packing: Arc<CapturePacking>,
        floor_reports: Arc<GitFloorReports>,
    ) -> Self {
        Self {
            reads,
            recorder: CommandCaptureService::new(git, checkout_lock, packing, floor_reports),
        }
    }

    /// The packing each snapshot's pack runs through, whose file work the stop ends.
    pub fn packing(&self) -> &CapturePacking {
        &self.recorder.packing
    }

    /// Records the checkout's project state at a workflow run's point as
    /// [`TurnSnapshotService::write_turn_snapshot`] does, answering once its ref is written, its
    /// pack following off the caller's path and, should it fail, left for the sweep to pack again.
    /// Never fails, as that does.
    pub async fn capture_turn_snapshot(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
    ) -> TurnSnapshotCaptureOutcome {
        self.recorder
            .pack_written(self.write_turn_snapshot(place, input).await)
    }

    /// Records the first files of this session and lineage before any copy or provider run.
    /// Returns false if the existing start belongs to another checkout.
    pub(crate) async fn capture_session_start(
        &self,
        place: Option<&Place>,
        checkout: &CheckoutCaptureInput,
    ) -> std::io::Result<bool> {
        if let Some(distribution) = distribution_place(place) {
            return self
                .recorder
                .request_capture(distribution, checkout, Capture::Start)
                .await;
        }
        self.recorder.capture_session_start(place, checkout).await
    }

    /// Records the checkout's project state (tracked plus non-ignored untracked files, a file over
    /// the size bound left out) as a snapshot commit at the ref of the input's point, a turn's end
    /// or a workflow run's point, in the owner's capture folder, running git for the project at
    /// `place`, answering once the ref is written, with the pack of what the snapshot borrows from
    /// the repository left to the caller. Never fails: every failure is logged and answered
    /// `Failed` with its step and cause, since a snapshot never holds up a run; a git lacking a
    /// feature is logged once per place and feature.
    pub async fn write_turn_snapshot(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
    ) -> WrittenTurnSnapshot {
        if let Some(distribution) = distribution_place(place) {
            let answer: std::io::Result<(TurnSnapshotCaptureOutcome, Option<CapturedCommit>)> =
                self.recorder
                    .request_capture(distribution, &input.checkout, Capture::Write(input.point))
                    .await;
            match answer {
                Ok((outcome, captured)) => WrittenTurnSnapshot {
                    outcome,
                    pack: captured.map(|captured| SnapshotPack {
                        captured,
                        packing: Arc::clone(&self.recorder.packing),
                        place: place.cloned(),
                    }),
                },
                Err(failure) => WrittenTurnSnapshot {
                    outcome: TurnSnapshotCaptureOutcome::Failed {
                        snapshot_ref: build_snapshot_ref(&input.point),
                        failed_step: CaptureStep::OpenCaptureFolder,
                        cause: failure.to_string(),
                    },
                    pack: None,
                },
            }
        } else {
            self.recorder.write_turn_snapshot(place, input).await
        }
    }

    /// Reads the checkout of the workflow run `workflow_run_id` as a point would record it, the
    /// same tree for the same project state, into the owner's capture folder, running git for the
    /// project at `place`, and packs what it borrows from the repository as a point's capture is
    /// packed; it writes no ref, so nothing can repoint it. It answers the tree, the commit naming
    /// it, whose trailers name the files left out, and the base it stands on, which a sweep needs
    /// to keep the tree readable once the repository drops that base. Never fails: every failure
    /// is logged and answered `Failed` with its step and cause.
    pub async fn capture_checkout_tree(
        &self,
        place: Option<&Place>,
        workflow_run_id: WorkflowRunId,
        checkout: &CheckoutCaptureInput,
    ) -> CheckoutTreeOutcome {
        if let Some(distribution) = distribution_place(place) {
            return self
                .recorder
                .request_capture(distribution, checkout, Capture::Tree(workflow_run_id))
                .await
                .unwrap_or_else(|failure| CheckoutTreeOutcome::Failed {
                    failed_step: CaptureStep::OpenCaptureFolder,
                    cause: failure.to_string(),
                });
        }
        self.recorder
            .capture_checkout_tree(place, workflow_run_id, checkout)
            .await
    }
}

impl SnapshotCheckout<'_> {
    // A failed ref rename can leave an earlier log entry. The latest
    // successful creator must match both the ref and this admission.
    async fn matches_binding(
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
    ) -> std::io::Result<bool> {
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
            .map_err(std::io::Error::other)?,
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
        // Locate through the packing service so a moved repository keeps its existing start.
        if let Some(store) =
            CaptureFolder::open_existing(&self.packing, owner, &repository, lineage).await?
            && let Some(bound) = matches(&store).await.map_err(std::io::Error::other)?
        {
            return Ok(bound);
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
        match self.pack_written(written) {
            TurnSnapshotCaptureOutcome::Captured { .. }
            | TurnSnapshotCaptureOutcome::AlreadyCaptured { .. } => {
                let store =
                    CaptureFolder::open_existing(&self.packing, owner, &repository, lineage)
                        .await?
                        .ok_or(std::io::ErrorKind::NotFound)?;
                matches(&store)
                    .await
                    .map_err(std::io::Error::other)?
                    .ok_or_else(|| std::io::ErrorKind::NotFound.into())
            }
            TurnSnapshotCaptureOutcome::Failed { cause, .. } => Err(std::io::Error::other(cause)),
        }
    }

    fn pack_written(&self, written: WrittenTurnSnapshot) -> TurnSnapshotCaptureOutcome {
        let WrittenTurnSnapshot { outcome, pack } = written;
        if let Some(pack) = pack {
            self.packing.folder_work().spawn(pack.run());
        }
        outcome
    }

    /// Writes a snapshot without consulting the database.
    pub(super) async fn write_turn_snapshot(
        &self,
        place: Option<&Place>,
        input: &TurnSnapshotCaptureInput,
    ) -> WrittenTurnSnapshot {
        self.write_snapshot(
            place,
            &input.checkout,
            Some(input.point.run_key()),
            build_snapshot_ref(&input.point),
            snapshot_subject(&input.point),
        )
        .await
    }

    async fn write_snapshot(
        &self,
        place: Option<&Place>,
        checkout: &CheckoutCaptureInput,
        run_key: Option<RunContextKey>,
        snapshot_ref: String,
        subject: &'static str,
    ) -> WrittenTurnSnapshot {
        let committed = self
            .hold_and_commit(place, run_key, Some(&snapshot_ref), subject, checkout)
            .await;
        let (held, committed) = match committed {
            Ok(held_and_committed) => held_and_committed,
            Err((failed_step, cause)) => {
                return WrittenTurnSnapshot {
                    outcome: TurnSnapshotCaptureOutcome::Failed {
                        snapshot_ref,
                        failed_step,
                        cause,
                    },
                    pack: None,
                };
            }
        };
        // Still under the hold, so no other capture of the checkout writes between.
        let binding = (subject == TURN_SNAPSHOT_SUBJECT)
            .then(|| checkout.source.snapshot_binding(checkout.lineage_id))
            .flatten();
        let tree = held.checkout(&self.git, place);
        let written = async {
            let prior = tree
                .write_create_only_ref(&snapshot_ref, &committed.snapshot_commit, binding.as_ref())
                .await?;
            if run_key.is_some()
                && let Some(binding) = binding.as_ref()
                && !tree
                    .matches_binding(
                        &snapshot_ref,
                        prior.as_ref().unwrap_or(&committed.snapshot_commit),
                        binding,
                    )
                    .await?
            {
                return Err(CaptureStepError::CheckoutMismatch);
            }
            Ok(prior)
        }
        .await;
        match written {
            Ok(None) => {
                committed.warn_skipped(run_key, Some(&snapshot_ref));
                let CommittedCheckout {
                    tree,
                    snapshot_commit,
                    base_commit,
                    skipped_embedded_repositories,
                    ..
                } = committed;
                let captured = release(held, snapshot_commit.clone(), tree, base_commit.clone());
                WrittenTurnSnapshot {
                    outcome: TurnSnapshotCaptureOutcome::Captured {
                        snapshot_ref,
                        snapshot_commit,
                        base_commit,
                        skipped_embedded_repositories,
                    },
                    pack: Some(SnapshotPack {
                        packing: Arc::clone(&self.packing),
                        place: place.cloned(),
                        captured,
                    }),
                }
            }
            Ok(Some(recorded)) => WrittenTurnSnapshot {
                outcome: TurnSnapshotCaptureOutcome::AlreadyCaptured {
                    snapshot_ref,
                    snapshot_commit: recorded,
                },
                pack: None,
            },
            Err(failure) => {
                let (failed_step, cause) =
                    fail_capture(run_key, Some(&snapshot_ref), CaptureStep::WriteRef, failure);
                WrittenTurnSnapshot {
                    outcome: TurnSnapshotCaptureOutcome::Failed {
                        snapshot_ref,
                        failed_step,
                        cause,
                    },
                    pack: None,
                }
            }
        }
    }

    /// Reads and packs the current tree on the checkout's disk.
    pub(super) async fn capture_checkout_tree(
        &self,
        place: Option<&Place>,
        workflow_run_id: WorkflowRunId,
        checkout: &CheckoutCaptureInput,
    ) -> CheckoutTreeOutcome {
        let run_key = Some(RunContextKey::from(workflow_run_id));
        let committed = self
            .hold_and_commit(
                place,
                run_key,
                None,
                WORKFLOW_RUN_SNAPSHOT_SUBJECT,
                checkout,
            )
            .await;
        let (held, committed) = match committed {
            Ok(held_and_committed) => held_and_committed,
            Err((failed_step, cause)) => {
                return CheckoutTreeOutcome::Failed { failed_step, cause };
            }
        };
        committed.warn_skipped(run_key, None);
        let CommittedCheckout {
            tree,
            snapshot_commit,
            base_commit,
            ..
        } = committed;
        let captured = release(
            held,
            snapshot_commit.clone(),
            tree.clone(),
            base_commit.clone(),
        );
        self.packing.pack(place, &captured).await;
        CheckoutTreeOutcome::Captured {
            tree,
            snapshot_commit,
            base_commit,
        }
    }

    // The start every capture of a run shares and its steps through the commit, under the
    // checkout's hold, which the caller lets go; a failure is logged once and answered with its
    // step and cause.
    pub(super) async fn hold_and_commit(
        &self,
        place: Option<&Place>,
        run_key: Option<RunContextKey>,
        snapshot_ref: Option<&str>,
        subject: &'static str,
        checkout: &CheckoutCaptureInput,
    ) -> Result<(HeldCheckout<'_>, CommittedCheckout), (CaptureStep, String)> {
        let held = match hold_checkout(
            &self.git,
            place,
            &self.checkout_lock,
            &self.packing,
            &self.floor_reports,
            checkout,
        )
        .await
        {
            Ok(held) => held,
            Err(CaptureStartFailure::BelowFloor) => {
                return Err((CaptureStep::GitFloor, GIT_BELOW_FLOOR_CAUSE.to_owned()));
            }
            Err(CaptureStartFailure::Failed(failed_step, failure)) => {
                return Err(fail_capture(run_key, snapshot_ref, failed_step, failure));
            }
        };
        match self
            .commit_checkout(&held, place, run_key, subject, checkout.captured_at)
            .await
        {
            Ok(committed) => {
                held.recheck(&self.git, place, checkout)
                    .await
                    .map_err(|failure| {
                        fail_capture(
                            run_key,
                            snapshot_ref,
                            CaptureStep::VerifyCheckoutRoot,
                            failure,
                        )
                    })?;
                Ok((held, committed))
            }
            Err((failed_step, failure)) => {
                Err(fail_capture(run_key, snapshot_ref, failed_step, failure))
            }
        }
    }

    // The capture's steps through its commit, each run at the top level of the verified checkout,
    // and the scratch index's removal after them whatever they did.
    async fn commit_checkout(
        &self,
        held: &HeldCheckout<'_>,
        place: Option<&Place>,
        run_key: Option<RunContextKey>,
        subject: &'static str,
        captured_at: Timestamp,
    ) -> Result<CommittedCheckout, (CaptureStep, CaptureStepError)> {
        let checkout = &held.checkout(&self.git, place);
        if checkout.capture_folder.is_plain() {
            let captured = capture_checkout(checkout, false, captured_at, true, subject).await?;
            return Ok(CommittedCheckout {
                tree: captured.tree,
                snapshot_commit: captured.commit,
                base_commit: captured.head,
                skipped_embedded_repositories: captured.skipped_embedded_repositories,
            });
        }
        // A name that meets no other, removed in the same call; no row or event stores it. In the
        // capture folder, outside every worktree, so it never shows in `ls-files -o` or
        // `git status`.
        let scratch_index = random_hex(SCRATCH_INDEX_NAME_BYTES)
            .map(|name| checkout.capture_folder.scratch_index(&name))
            .map_err(CaptureStepError::ScratchIndexName)
            .map_err(at(CaptureStep::PrepareScratchIndex))?;
        let committed = self
            .run_capture_steps(
                checkout,
                held.is_sparse_root,
                subject,
                captured_at,
                &scratch_index,
            )
            .await;
        // Never outlives the capture, nor does the lock file a git ended mid-write leaves beside
        // it; a failed removal is logged, never put in place of the capture's own outcome.
        let lock_file = index_lock_path(&scratch_index);
        for removal_path in [scratch_index, lock_file] {
            let removed_path = removal_path.clone();
            let removing = checkout
                .capture_folder
                .work()
                .run_blocking(move || remove_tree(&removed_path));
            let removed = joined(removing.await);
            if let Err(failure) = removed {
                CaptureDiagnostic::ScratchIndexCleanupFailed {
                    run_key,
                    scratch_index_path: removal_path,
                    detail: failure,
                }
                .warn();
            }
        }
        committed
    }

    // The steps of one capture through its commit, staged into `scratch_index`, the commit taking
    // `subject` and `captured_at`.
    async fn run_capture_steps(
        &self,
        checkout: &SnapshotCheckout<'_>,
        is_sparse_root: bool,
        subject: &'static str,
        captured_at: Timestamp,
        scratch_index: &Path,
    ) -> Result<CommittedCheckout, (CaptureStep, CaptureStepError)> {
        use CaptureStep as Step;

        let indexes = checkout.capture_folder.indexes_folder();
        joined(
            checkout
                .capture_folder
                .work()
                .run_blocking(move || create_private_folder(&indexes))
                .await,
        )
        .map_err(CaptureStepError::IndexFolder)
        .map_err(at(Step::PrepareScratchIndex))?;
        let base_commit = checkout
            .resolve_base_commit()
            .await
            .map_err(at(Step::ResolveBase))?;

        if is_sparse_root && base_commit.is_some() {
            // The live index, not `read-tree <base>`: a read-tree index lacks skip-worktree bits,
            // so staging would re-stat each out-of-cone path, find it absent and drop it. The live
            // index also carries legitimate differences from `HEAD` (`git add --sparse`). With no
            // commit yet nothing is skipped, and a fresh repository may have no live index.
            checkout
                .seed_scratch_index_from_live_index(scratch_index)
                .await
                .map_err(at(Step::SeedIndex))?;
        } else {
            checkout
                .seed_index_from_base(scratch_index, base_commit.as_ref())
                .await
                .map_err(at(Step::SeedIndex))?;
        }

        // `-c` lists the seeded base paths again so `--add --remove` re-stats each one; `-o` adds
        // untracked files under the tree's own `.gitignore` rules only.
        let arguments =
            checkout.on_index_copy(&["ls-files", "-co", EXCLUDE_PER_DIRECTORY_GITIGNORE, "-z"]);
        let call = GitCall::read(arguments).with_environment("GIT_INDEX_FILE", scratch_index);
        let full_listing = checkout
            .git
            .run(checkout.place, call)
            .await
            .map_err(at(Step::ListPaths))?
            .stdout;

        // Every entry is in the cone unless the root is sparse, where git's own matcher decides.
        let partition = if is_sparse_root {
            checkout
                .partition_listing_by_cone(&full_listing)
                .await
                .map_err(at(Step::CheckSparseRules))?
        } else {
            SparseListingPartition {
                in_cone_listing: full_listing.as_slice().into(),
                out_of_cone_entries: Vec::new(),
            }
        };
        let mut sizes = checkout
            .partition_listing_by_size(&partition.in_cone_listing)
            .await
            .map_err(at(Step::ReadPathSizes))?;
        if subject == TURN_SNAPSHOT_SUBJECT {
            let (ignored, ()) =
                tokio::try_join!(ignored_on_index(checkout, scratch_index), async {
                    sizes
                        .verify_filters(checkout, scratch_index)
                        .await
                        .map_err(at(Step::ReadPathSizes))
                },)?;
            sizes.protect_omitted(
                split_nul_terminated_listing_bytes(&ignored)
                    .chain(partition.out_of_cone_entries.iter().copied()),
            );
        }
        let listing: &[u8] = &sizes.staged_listing;

        checkout
            .stage_listing(scratch_index, listing)
            .await
            .map_err(at(Step::StagePaths))?;

        let skipped_embedded_repositories = checkout
            .normalize_embedded_repositories(scratch_index, listing)
            .await
            .map_err(at(Step::NormalizeEmbeddedRepositories))?;

        let tree = checkout
            .write_snapshot_tree(scratch_index)
            .await
            .map_err(at(Step::WriteTree))?;

        // Read back from the tree just written: the out-of-cone entries the tree lacks. The live
        // index seed already carries the ordinary skip-worktree ones.
        let sparse_boundary_paths = if is_sparse_root {
            Some(
                checkout
                    .derive_sparse_boundary_paths(&tree, &partition.out_of_cone_entries)
                    .await
                    .map_err(at(Step::WriteTree))?,
            )
        } else {
            None
        };

        let snapshot_commit = checkout
            .commit_snapshot_tree(
                &tree,
                base_commit.as_ref(),
                subject,
                &skipped_embedded_repositories,
                sparse_boundary_paths.as_deref(),
                &sizes.left_out_entries,
                &sizes.evidence,
                captured_at,
            )
            .await
            .map_err(at(Step::CommitTree))?;

        Ok(CommittedCheckout {
            tree,
            snapshot_commit,
            base_commit,
            skipped_embedded_repositories: skipped_embedded_repositories
                .iter()
                .map(|path| String::from_utf8_lossy(path).into_owned())
                .collect(),
        })
    }
}

// Lets the checkout go, so the next capture of it does not wait, and answers the capture
// `snapshot_commit` of `tree` on `base_commit` for its pack.
fn release(
    held: HeldCheckout<'_>,
    snapshot_commit: GitObjectId,
    tree: GitObjectId,
    base_commit: Option<GitObjectId>,
) -> CapturedCommit {
    let HeldCheckout {
        capture_folder,
        hold,
        ..
    } = held;
    drop(hold);
    CapturedCommit::new(capture_folder, snapshot_commit, tree, base_commit)
}

// The commit subject of a snapshot at `point`: a turn's, or a workflow run's.
fn snapshot_subject(point: &RunSnapshotPoint) -> &'static str {
    match point {
        RunSnapshotPoint::Turn { .. } => TURN_SNAPSHOT_SUBJECT,
        RunSnapshotPoint::WorkflowRun { .. } => WORKFLOW_RUN_SNAPSHOT_SUBJECT,
    }
}

// The one place a run's capture failure is reported: the log, with the ref the capture would have
// written (`None` for a checkout read), then the step and its cause for the caller's outcome.
fn fail_capture(
    run_key: Option<RunContextKey>,
    snapshot_ref: Option<&str>,
    failed_step: CaptureStep,
    failure: CaptureStepError,
) -> (CaptureStep, String) {
    let cause = describe_error(&failure);
    CaptureDiagnostic::CaptureFailed {
        run_key,
        snapshot_ref: snapshot_ref.map(str::to_owned),
        failed_step,
        detail: Box::new(failure),
    }
    .warn();
    (failed_step, cause)
}

#[cfg(test)]
mod tests;
