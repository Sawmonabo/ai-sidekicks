//! The original file decision and the progress of each path survive a lost reply.
//! Only the session owner acknowledges a reservation or a verified completion.

use std::collections::HashSet;
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::restore::{SessionRestoreAlsoChanged, SessionRestoreSkipReason};
use sidekicks_platforms::FileFacts;
use sidekicks_workspace::folder::canonical_path::folder_key;
use sidekicks_workspace::git::diff::checkout_head;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::{mpsc, oneshot};

use super::preparation::{Eligible, Proof};
use super::publication::Stage;
use super::{
    COPIES_LOCK, CaptureRoot, Checkpoint, CheckpointFiles, CopyHold, Counts, FilePlan,
    FilesPutBack, PutBackError, RecoveryRead, failure,
};
use crate::checkpoints::distribution;
use crate::checkpoints::store::StoredCheckpointVersion;

/// The immutable scope approved before the conversation cut and its per-path receipts.
#[derive(Clone, Serialize, Deserialize)]
pub struct PreparedFiles {
    point: Checkpoint,
    plan: FilePlan,
    included: Vec<SessionRestoreAlsoChanged>,
    compared: Vec<Sha256Hex>,
    batch: Batch,
    // Cover temporary recovery images until the durable row owns them.
    #[serde(skip)]
    copies: Option<CopyHold>,
}

/// Persist under the already admitted restore key. An error refuses further publication.
pub trait FileProgress: Send + Sync {
    /// Return only after the progress is durable, including a new stage's identity.
    fn save<'a>(
        &'a self,
        files: &'a PreparedFiles,
        index: usize,
    ) -> BoxFuture<'a, Result<(), Box<dyn Error + Send + Sync>>>;
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(in crate::checkpoints) struct Batch {
    pub(super) paths: Vec<PathState>,
    pub(super) head: Option<GitObjectId>,
    pub(super) incomplete: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum PathState {
    Pending(Box<Eligible>, Option<Box<Stage>>),
    Restored {
        lines: u64,
        published: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        shadow: Option<Box<PublishedShadow>>,
    },
    Skipped(SessionRestoreSkipReason),
    Failed(String),
}

/// Distinguish an actual replacement from a verified match at the destination.
pub(in crate::checkpoints) enum PathResult {
    Unconfirmed,
    Published(Option<Box<PublishedShadow>>),
    AlreadyRestored,
}

/// The visible file after the final clone comparison. Its mode comes from the
/// frozen selection, and its identity must belong to the admitted payload.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::checkpoints) struct PublishedShadow {
    pub(in crate::checkpoints) facts: FileFacts,
    pub(in crate::checkpoints) mode: u32,
}

// Guests can report progress on a frozen index. They cannot supply paths,
// new permissions, different saved images or additional checkout evidence.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::checkpoints) struct Change {
    pub(super) index: usize,
    pub(super) step: Step,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Step {
    Reserved(Box<Stage>),
    Ready(Option<Proof>),
    Withdrawing,
    Released(Option<Proof>),
    Restored(Option<Proof>),
    Skipped(SessionRestoreSkipReason),
}

impl PathState {
    pub(super) fn advance(&mut self, step: Step) -> io::Result<()> {
        let Self::Pending(eligible, stage) = self else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        match step {
            Step::Reserved(value) if stage.is_none() => *stage = Some(value),
            Step::Ready(proof) => stage
                .as_mut()
                .ok_or(io::ErrorKind::InvalidData)?
                .ready(proof)?,
            Step::Withdrawing => {
                stage
                    .as_mut()
                    .ok_or(io::ErrorKind::InvalidData)?
                    .withdrawing = true;
            }
            Step::Released(original) if stage.is_some() => {
                eligible.returned(original)?;
                *stage = None;
            }
            Step::Restored(published) => {
                let already_done =
                    eligible.satisfied || (eligible.saved.is_none() && eligible.original.is_none());
                let wrote = match (stage.as_ref(), already_done) {
                    (None, true) => false,
                    (Some(stage), false) if stage.may_have_published() => true,
                    _ => return Err(io::ErrorKind::InvalidData.into()),
                };
                if let Some(proof) = published
                    && !stage.as_ref().is_some_and(|stage| stage.published(proof))
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                *self = Self::Restored {
                    lines: eligible.lines,
                    published: wrote,
                    shadow: published.map(|proof| {
                        Box::new(PublishedShadow {
                            facts: proof.facts,
                            mode: eligible.mode,
                        })
                    }),
                };
            }
            Step::Skipped(reason) => *self = Self::Skipped(reason),
            Step::Reserved(_) | Step::Released(_) => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(in crate::checkpoints) struct Reporter(mpsc::Sender<(Change, oneshot::Sender<bool>)>);

impl Reporter {
    pub(in crate::checkpoints) async fn confirm(self, change: Change) -> bool {
        let (reply, answer) = oneshot::channel();
        self.0.send((change, reply)).await.is_ok() && answer.await.unwrap_or(false)
    }
}

impl Batch {
    pub(in crate::checkpoints) fn outcome(
        &self,
        plan: &FilePlan,
        mut failures: Vec<String>,
    ) -> FilesPutBack {
        let mut counts = Counts::default();
        if self.incomplete {
            failures.push("Some files at this message could not be verified".to_owned());
        }
        for (stored, state) in plan.versions.iter().zip(&self.paths) {
            match state {
                PathState::Restored { lines, .. } => counts.restored(*lines),
                PathState::Skipped(reason) => counts.skip(&stored.version, *reason),
                PathState::Failed(reason) => failures.push(reason.clone()),
                PathState::Pending(..) => {}
            }
        }
        if failures.is_empty() {
            if self
                .paths
                .iter()
                .any(|state| matches!(state, PathState::Pending(..)))
            {
                failures.push("Some files still need to be verified.".to_owned());
            } else {
                return FilesPutBack::Restored(counts.outcome());
            }
        }
        let failure = failure(failures.join("\n"));
        if counts.files == 0 && counts.skipped.is_empty() {
            FilesPutBack::Failed(failure)
        } else {
            FilesPutBack::Partial {
                outcome: counts.outcome(),
                failure,
            }
        }
    }
}

impl PreparedFiles {
    /// Retain a missing command capture alongside the files we can still verify.
    pub fn mark_incomplete(&mut self) {
        self.batch.incomplete = true;
    }

    /// Check the complete selection before accepting a durable receipt on retry.
    pub fn matches(
        &self,
        point: &Checkpoint,
        include: &[SessionRestoreAlsoChanged],
        compared: &[Sha256Hex],
    ) -> bool {
        self.point == *point
            && self.plan.session_id == point.session_id
            && self.plan.bring_back == point.is_bring_back()
            && self.included == include
            && self.compared == compared
            && self.plan.versions.len() == self.batch.paths.len()
            && self.plan.anchor_paths.is_empty()
    }

    /// Serialize only the changed member of the existing batch for its database update.
    pub fn path_json(&self, index: usize) -> Result<String, serde_json::Error> {
        let state = self
            .batch
            .paths
            .get(index)
            .ok_or_else(|| serde_json::Error::io(io::ErrorKind::InvalidData.into()))?;
        serde_json::to_string(state)
    }

    /// Report all verified paths after an interruption or a permanent file failure.
    /// A staged file needs its own explanation even when the whole checkout failed.
    pub fn outcome(&self, error: Option<&PutBackError>) -> FilesPutBack {
        let mut failures = Vec::new();
        if let Some(error) = error {
            failures.push(error.to_string());
        }
        for (stored, state) in self.plan.versions.iter().zip(&self.batch.paths) {
            if let PathState::Pending(_, stage) = state
                && (error.is_none() || stage.is_some())
            {
                failures.push(state.failure_at(
                    Path::new(stored.version.path.as_str()),
                    &"Could not verify the file",
                ));
            }
        }
        self.batch.outcome(&self.plan, failures)
    }

    /// A lost reply cannot settle a stage that may still need reconciliation.
    pub fn has_pending_stage(&self) -> bool {
        self.batch
            .paths
            .iter()
            .any(|state| matches!(state, PathState::Pending(_, Some(_))))
    }

    /// A prior completion cannot authorize resending an edited message after
    /// an interruption. This operation leaves those paths alone on recovery.
    pub fn has_completed(&self) -> bool {
        self.batch
            .paths
            .iter()
            .any(|state| matches!(state, PathState::Restored { .. }))
    }

    /// A skipped file, an unadmitted stage and a verified withdrawal leave
    /// the selected writes alone.
    pub(in crate::checkpoints) fn into_path_results(
        self,
    ) -> impl Iterator<Item = (StoredCheckpointVersion, PathResult)> {
        self.plan
            .versions
            .into_iter()
            .zip(self.batch.paths)
            .filter_map(|(version, state)| match state {
                PathState::Pending(_, Some(stage)) if stage.may_have_published() => {
                    Some((version, PathResult::Unconfirmed))
                }
                PathState::Restored {
                    published: true,
                    shadow,
                    ..
                } => Some((version, PathResult::Published(shadow))),
                PathState::Restored { .. } => Some((version, PathResult::AlreadyRestored)),
                PathState::Pending(..) | PathState::Skipped(_) | PathState::Failed(_) => None,
            })
    }

    /// An accepted file is still unresolved. Final skips and verified successes never retry.
    pub fn requires_retry(&self) -> bool {
        self.batch
            .paths
            .iter()
            .any(|state| matches!(state, PathState::Pending(..)))
    }

    async fn record(&mut self, change: Change, progress: &dyn FileProgress) -> io::Result<()> {
        let state = self
            .batch
            .paths
            .get_mut(change.index)
            .ok_or(io::ErrorKind::InvalidData)?;
        let previous = state.clone();
        state.advance(change.step)?;
        if let Err(error) = progress.save(self, change.index).await {
            self.batch.paths[change.index] = previous;
            return Err(io::Error::other(error));
        }
        Ok(())
    }
}

impl CheckpointFiles {
    /// Freeze eligibility under the checkout lock. Read all required saved files and
    /// inspect all destinations before any publication or conversation cut.
    pub async fn prepare_files(
        &self,
        point: &Checkpoint,
        include: &[SessionRestoreAlsoChanged],
        compared: &[Sha256Hex],
    ) -> Result<PreparedFiles, PutBackError> {
        let selected = self.select(point, None).await?;
        let mut plan = selected.plan;
        plan.apply_consent(point, compared, include);
        let git = self.turn_capture.snapshots().packing().git();
        // Only the host receipt needs the write chain. Keep it out of the
        // guest request and the local worker's copy of the plan.
        let history = plan
            .versions
            .iter_mut()
            .map(|stored| stored.history.take())
            .collect::<Vec<_>>();
        let batch = if plan.is_empty() {
            Batch::default()
        } else if let Some(place) = distribution_place(plan.place.as_ref()) {
            distribution::prepare(git, place, &plan).await?
        } else {
            plan.clone()
                .preflight(git, self.capture_root(), &self.folder_work)
                .await?
        };
        if batch.paths.len() != plan.versions.len() {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        for (stored, writes) in plan.versions.iter_mut().zip(history) {
            stored.history = writes;
        }
        Ok(PreparedFiles {
            point: point.clone(),
            plan,
            included: include.to_vec(),
            compared: compared.to_vec(),
            batch,
            copies: Some(selected.copies),
        })
    }

    /// Apply only the unacknowledged paths of an accepted restore, keeping prior successes.
    /// The queue checks whether an error can settle the grant before reporting failure.
    pub async fn apply_files(
        &self,
        point: &Checkpoint,
        files: &mut PreparedFiles,
        progress: &dyn FileProgress,
    ) -> Result<FilesPutBack, PutBackError> {
        let failures = self.resume(point, files, progress).await?;
        Ok(files.batch.outcome(&files.plan, failures))
    }

    async fn resume(
        &self,
        point: &Checkpoint,
        files: &mut PreparedFiles,
        progress: &dyn FileProgress,
    ) -> Result<Vec<String>, PutBackError> {
        if !files.matches(point, &files.included, &files.compared) {
            return Err(PutBackError::NoCheckout);
        }
        if files.plan.is_empty() {
            return Ok(Vec::new());
        }
        let selected = self.working_folder(point).await?;
        // Check before even resolving a distribution's lock key.
        if !files.plan.matches_folder(&selected) {
            return Err(PutBackError::NoCheckout);
        }
        let git = self.turn_capture.snapshots().packing().git();
        let root = files
            .plan
            .checkout_root
            .as_deref()
            .ok_or(PutBackError::NoCheckout)?;
        let key = folder_key(git, selected.place.as_ref(), root).await?;
        let _lock = self.checkout_lock.acquire(key).await;
        if self.working_folder(point).await? != selected {
            return Err(PutBackError::NoCheckout);
        }
        if files.copies.is_none() {
            files.copies = Some(Arc::new(COPIES_LOCK.read(point.session_id).await));
        }
        let mut plan = files.plan.clone();
        if point.compares_live_files() {
            // Do not re-diff this checkout. It already includes completed replacements.
            plan.check_recovery_writers(&self.reads, point, RecoveryRead::Resume)
                .await?;
            plan.apply_consent(point, &files.compared, &files.included);
        } else {
            let mut fresh = self.read(point, None, files.copies.clone()).await?;
            fresh.apply_consent(point, &files.compared, &files.included);
            plan.limit_to_frozen_writes(fresh);
        }
        // Leave the frozen evidence in files.plan for final settlement.
        for stored in &mut plan.versions {
            stored.history = None;
        }
        if distribution_place(plan.place.as_ref()).is_some() {
            // Consent is settled per writer. The guest consumes only excluded_paths,
            // so send each exclusion once, even after many new writers. Leave
            // the stored selection and the branch-move reason intact.
            let mut remaining = plan
                .versions
                .iter()
                .map(|stored| &stored.version.path)
                .collect::<HashSet<_>>();
            plan.branch_moved.retain(|path| remaining.contains(path));
            plan.also_changed_by.retain_mut(|other| {
                other.paths.retain(|path| remaining.remove(path));
                !other.paths.is_empty()
            });
        }
        // Keep the same checkout hold and frozen selection across a lost
        // acknowledgment. A second pass only visits unverified paths and
        // performs final storage verification, even if the last path was saved.
        let (recorded, result) = self.publish_batch(git, &plan, files, progress).await;
        let Err(PutBackError::InterruptedReply(lost)) = result else {
            return result;
        };
        // A release clears its stage, and a skip can be the first durable
        // answer. Either proves the guest began work. On resume, an earlier
        // reservation or completion also needs reconciliation.
        if !recorded
            && !files.batch.paths.iter().any(|state| {
                matches!(
                    state,
                    PathState::Pending(_, Some(_)) | PathState::Restored { .. }
                )
            })
        {
            // No progress to reconcile. Report the transport failure once.
            return Err(lost.into());
        }
        if self.working_folder(point).await? != selected {
            return Err(PutBackError::NoCheckout);
        }
        self.publish_batch(git, &plan, files, progress).await.1
    }

    async fn publish_batch(
        &self,
        git: &GitRunner,
        plan: &FilePlan,
        files: &mut PreparedFiles,
        progress: &dyn FileProgress,
    ) -> (bool, Result<Vec<String>, PutBackError>) {
        let (tx, mut rx) = mpsc::channel(1);
        let reporter = Reporter(tx);
        let batch = files.batch.clone();
        let applying = async move {
            if let Some(place) = distribution_place(plan.place.as_ref()) {
                return distribution::apply(git, place, plan, &batch, reporter).await;
            }
            let mut plan = plan.clone();
            let data = self.capture_root();
            plan.verify_pending(git, &batch, &self.folder_work).await?;
            let git = git.clone();
            self.folder_work
                .run_blocking(move || {
                    let mut batch = batch;
                    plan.publish(
                        &git,
                        &data,
                        None,
                        &mut batch,
                        Some(&mut |change| {
                            if tokio::runtime::Handle::current()
                                .block_on(reporter.clone().confirm(change))
                            {
                                Ok(())
                            } else {
                                Err(io::ErrorKind::Interrupted.into())
                            }
                        }),
                    )
                })
                .await?
                .map_err(PutBackError::from)
        };
        tokio::pin!(applying);
        let mut saved = None;
        loop {
            tokio::select! {
                result = &mut applying => return match saved {
                    Some(Err(error)) => (false, Err(PutBackError::Unconfirmed(error))),
                    Some(Ok(())) => (true, result),
                    None => (false, result),
                },
                Some((change, reply)) = rx.recv() => {
                    if !matches!(saved, Some(Err(_))) {
                        saved = Some(files.record(change, progress).await);
                    }
                    // Even if the receiver stopped waiting, poll the writer to completion.
                    let _delivery = reply.send(matches!(saved, Some(Ok(()))));
                }
            }
        }
    }
}

impl FilePlan {
    pub(in crate::checkpoints) async fn preflight(
        mut self,
        git: &GitRunner,
        data: CaptureRoot,
        work: &OwnerFolderWork,
    ) -> Result<Batch, PutBackError> {
        let _ = self.verify_here(git, None, work).await?;
        let head = self.head(git).await?;
        let mut batch = work
            .run_blocking(move || self.prepare_here(&data, None))
            .await??;
        batch.head = head;
        Ok(batch)
    }

    async fn head(&self, git: &GitRunner) -> Result<Option<GitObjectId>, PutBackError> {
        if !self.is_git || self.origins.is_empty() {
            return Ok(None);
        }
        let root = self
            .checkout_root
            .as_deref()
            .ok_or(PutBackError::NoCheckout)?;
        Ok(checkout_head(git, None, root).await?)
    }

    /// Do not reverse commits made between the approved comparison and a retry.
    pub(in crate::checkpoints) async fn verify_pending(
        &mut self,
        git: &GitRunner,
        batch: &Batch,
        work: &OwnerFolderWork,
    ) -> Result<(), PutBackError> {
        let _ = self.verify_here(git, None, work).await?;
        let head = self.head(git).await?;
        if self.is_git && !self.origins.is_empty() && head != batch.head {
            self.head_moves.push((batch.head.clone(), head));
            self.protect_commits(git).await?;
        }
        Ok(())
    }
}
