//! Restore the earliest recorded image in each path's reach or a saved turn for a fork.
//! Applying the same plan checks the live checkout again before touching each path.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreFileOutcome, SessionRestorePreviewResponse,
    SessionRestoreSkipReason, SessionRestoreSkippedFile, SessionRestoreUncoveredWork,
};
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_workspace::folder::canonical_path::folder_key;
use sidekicks_workspace::git::diff::DiffError;
use sidekicks_workspace::git::diff::working::{committed_paths, unmerged_paths};
use sidekicks_workspace::git::is_checkout_path;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::git::turn_snapshot::service::recovery::TurnComparison;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::creation::fork::{ForkChanges, ForkRestore, ForkWorktree};
use sidekicks_workspace::trust_envelope::is_contained_at;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};

use super::after_images::AfterImage;
use super::command_windows::versions::checkout_path;
use super::command_windows::{CommandWindowSettleError, CommandWindows};
use super::copies::COPIES_LOCK;
use super::restore_cuts::FilesPutBack;
use super::schema::{CheckpointVersionContent, NotKeptReason};
use super::shadows::{CaptureRoot, SelectedClone, ShadowFiles};
use super::store::files::{CopyHold, FilePlan, FileRead, read_file_plan};
use super::store::shadows::{Shadow, ShadowId};
use super::store::{Checkpoint, CheckpointBoundary, CheckpointVersion};
use crate::run::turn_capture::{LastRunSettled, LastRunUnreadError, TurnCapture};

pub(super) mod continuity;
mod fork;
mod preparation;
pub(super) mod progress;
mod publication;

pub use progress::{FileProgress, PreparedFiles};

struct Selection<'a> {
    _locked: Vec<KeyHold<'a, PathBuf>>,
    copies: CopyHold,
    plan: FilePlan,
    fork: Option<ForkRestore>,
}

/// Only the accepted recovery needs the exact writes behind the shared paths.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RecoveryRead {
    Preview,
    Freeze,
    Resume,
}

pub use super::store::files::HeldFilePlan;

/// The prepared reads for restore metadata, copies, coverage and a saved retry.
pub const RESTORE_STATEMENT_CAPACITY: usize = 24;

/// Counts complete lines and the final unterminated line across chunks of one image.
#[derive(Default)]
pub(super) struct LineCount {
    complete: u64,
    unfinished: bool,
}

impl LineCount {
    /// Includes the next chunk in file order.
    pub(super) fn observe(&mut self, bytes: &[u8]) {
        if let Some(last) = bytes.last() {
            self.complete += memchr::memchr_iter(b'\n', bytes).count() as u64;
            self.unfinished = *last != b'\n';
        }
    }

    /// The number of lines seen, including an unterminated last line.
    pub(super) fn lines(&self) -> u64 {
        self.complete + u64::from(self.unfinished)
    }
}

/// Shared reads and file work for preview and restore of a session's current checkout.
pub struct CheckpointFiles {
    /// The checkpoint store.
    pub reads: Arc<DatabaseReadPool>,
    /// The commands whose closes commit the last images of stopped work.
    pub windows: Arc<CommandWindows>,
    /// The start's coverage pass.
    pub turn_capture: Arc<TurnCapture>,
    /// Shared with checkout setup and turn captures.
    pub checkout_lock: Arc<KeyedLock<PathBuf>>,
    /// Tracks blocking work through shutdown.
    pub folder_work: OwnerFolderWork,
}

/// Why the restore's rows or its checkout could not be read.
#[derive(Debug, thiserror::Error)]
pub enum PutBackError {
    /// The saved turn could not be compared with the fork base.
    #[error("The saved files for this message are unavailable")]
    MissingAnchor,
    /// The cloud task has no current, recorded application to undo.
    #[error("The saved changes for this cloud task are unavailable.")]
    MissingPatch,
    /// The read pool was unavailable.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A checkpoint row could not be read.
    #[error(transparent)]
    Read(#[from] rusqlite::Error),
    /// A recorded folder list could not be read.
    #[error(transparent)]
    Folders(#[from] serde_json::Error),
    /// The session's working folder could not be read.
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    /// The last run's missing turn ends could not be read.
    #[error(transparent)]
    Captures(#[from] LastRunUnreadError),
    /// A close could not be checked.
    #[error(transparent)]
    Close(#[from] CommandWindowSettleError),
    /// The last agreed turn's files could not be compared.
    #[error(transparent)]
    Snapshot(#[from] sidekicks_workspace::git::turn_snapshot::service::recovery::TurnChangesError),
    /// Git could not identify the files protected by a commit or unresolved merge.
    #[error(transparent)]
    Comparison(#[from] sidekicks_workspace::git::diff::DiffError),
    /// The checkout is unavailable.
    #[error("The session has no working folder")]
    NoCheckout,
    /// The file work was interrupted.
    #[error(transparent)]
    Interrupted(#[from] tokio::task::JoinError),
    /// The accepted operation still owns a write or receipt with no durable reply.
    #[error("The file restore could not be confirmed. {0}")]
    Unconfirmed(#[source] io::Error),
    /// A settled operation lost the response needed to reconcile its files.
    #[error("The file restore reply was interrupted. {0}")]
    InterruptedReply(#[source] io::Error),
    /// The checkout could not be opened.
    #[error(transparent)]
    Checkout(#[from] io::Error),
}

impl CheckpointFiles {
    /// Keep the selected copies alive across setup and provider handoff.
    pub(crate) async fn hold_plan(&self, point: &Checkpoint) -> HeldFilePlan {
        let copies = Arc::new(COPIES_LOCK.read(point.session_id).await);
        HeldFilePlan {
            point: point.clone(),
            plan: self.read(point, None, Some(Arc::clone(&copies))).await,
            copies,
        }
    }

    /// Adds file counts, skips and capture gaps. Provider-only work needs a fresh comparison.
    pub async fn preview(
        &self,
        point: &Checkpoint,
        response: &mut SessionRestorePreviewResponse,
        read_bound: i64,
    ) -> Result<(), PutBackError> {
        let settled = self.turn_capture.wait_for_last_run().await?;
        let mut plan = self.read(point, Some((settled, read_bound)), None).await?;
        if point.compares_live_files() {
            plan.check_recovery_writers(&self.reads, point, RecoveryRead::Preview)
                .await?;
        }
        let plan = self.check_links(plan, None).await?;
        self.describe(point, plan, response);
        Ok(())
    }

    fn describe(
        &self,
        point: &Checkpoint,
        plan: FilePlan,
        response: &mut SessionRestorePreviewResponse,
    ) {
        let mut counts = Counts::default();
        response.compared_files = plan.comparisons(point).map(|(_, digest)| digest).collect();
        for stored in &plan.versions {
            let version = &stored.version;
            match plan.action(version) {
                FileAction::Skip(reason) => counts.skip(version, reason),
                FileAction::Failed => {}
                FileAction::Restore(_) => match &version.content {
                    CheckpointVersionContent::Copy { line_count, .. } => {
                        counts.restored(*line_count);
                    }
                    CheckpointVersionContent::Shadow { line_count, .. } => {
                        counts.restored(line_count.unwrap_or_default());
                    }
                    CheckpointVersionContent::Created => counts.restored(0),
                    CheckpointVersionContent::NotKept { .. } => {}
                },
            }
        }
        let outcome = counts.outcome();
        response.file_count = outcome.restored_file_count;
        response.line_count = outcome.restored_line_count;
        response.skipped = outcome.skipped;
        response.commands_ran_after_point = plan.coverage.commands_ran_after_point;
        response.ignored_folders = plan.coverage.ignored_folders;
        response.also_changed_by = plan.also_changed_by;
        response.uncovered_work = plan.coverage.uncovered;
        if !point.is_helper()
            && self.windows.has_failed_capture(point.session_id)
            && !response
                .uncovered_work
                .iter()
                .any(|item| matches!(item, SessionRestoreUncoveredWork::UnrecordedCommand {}))
        {
            response
                .uncovered_work
                .push(SessionRestoreUncoveredWork::UnrecordedCommand {});
        }
    }

    /// Waits for the database writes of stopped command windows in the undo's reach.
    /// Return whether all of those captures completed successfully.
    pub async fn capture_after(&self, point: &Checkpoint) -> Result<bool, PutBackError> {
        Ok(self.windows.wait_for_closes(point).await?)
    }

    /// Put a held fork anchor into its new worktree. A fork has no undo receipt.
    pub(crate) async fn put_back(
        &self,
        point: &Checkpoint,
        tree: &ForkWorktree,
        held: HeldFilePlan,
    ) -> FilesPutBack {
        let result = async {
            let selected = self.select(point, Some((tree, held))).await?;
            let git = self.turn_capture.snapshots().packing().git();
            let plan = selected.plan;
            let fork = selected.fork.ok_or(PutBackError::NoCheckout)?;
            if let Some(place) = sidekicks_workspace::wsl::distribution_place(plan.place.as_ref()) {
                return super::distribution::restore_fork(git, place, &plan, fork)
                    .await
                    .map_err(PutBackError::from);
            }
            plan.restore_fork(git, self.capture_root(), fork, &self.folder_work)
                .await
        }
        .await;
        result.unwrap_or_else(|error| FilesPutBack::Failed(failure(error.to_string())))
    }

    fn capture_root(&self) -> CaptureRoot {
        CaptureRoot::Native(self.windows.storage().clone())
    }

    async fn read(
        &self,
        point: &Checkpoint,
        preview: Option<(LastRunSettled, i64)>,
        copies: Option<CopyHold>,
    ) -> Result<FilePlan, PutBackError> {
        if point.compares_live_files() {
            return self
                .windows
                .read_turn_plan(
                    point,
                    self.turn_capture.snapshots(),
                    if point.boundary == CheckpointBoundary::Start {
                        TurnComparison::Start
                    } else {
                        TurnComparison::Recovery
                    },
                    copies,
                )
                .await;
        }
        let point = point.clone();
        let windows = Arc::clone(&self.windows);
        self.reads
            .read(ReadLength::Long, move |reader| {
                let preview = preview
                    .map(|(settled, bound)| FileRead::Preview(settled, bound, windows.as_ref()));
                read_file_plan(reader, &point, preview)
            })
            .await
    }

    async fn working_folder(
        &self,
        point: &Checkpoint,
    ) -> Result<SessionWorkingFolder, PutBackError> {
        let session = point.session_id;
        self.reads
            .read(ReadLength::Short, move |reader| {
                read_working_folder(reader, &session).map_err(PutBackError::from)
            })
            .await
    }

    async fn select(
        &self,
        point: &Checkpoint,
        destination: Option<(&ForkWorktree, HeldFilePlan)>,
    ) -> Result<Selection<'_>, PutBackError> {
        // A fork selected its copies before creation. Recovery itself locks the
        // checkout to take the comparison snapshot. Ordinary Undo must instead
        // read all writers and check consent after acquiring the checkout.
        let (destination, prepared) = match destination {
            Some((tree, held)) if &held.point == point => (Some(tree), Some(held)),
            Some(_) => return Err(PutBackError::NoCheckout),
            None if point.compares_live_files() => (None, Some(self.hold_plan(point).await)),
            None => (None, None),
        };
        let git = self.turn_capture.snapshots().packing().git();
        let selected = self.working_folder(point).await?;
        let mut keys = Vec::new();
        let place = selected.place.as_ref();
        if let Some(repo) = &selected.repository {
            keys.push(folder_key(git, place, repo.checkout()).await?);
        }
        let fork = if let Some(tree) = destination {
            let repo = selected
                .repository
                .as_ref()
                .ok_or(PutBackError::NoCheckout)?;
            let fork = tree
                .restore_target(place, repo.repo_mount_id)
                .ok_or(PutBackError::NoCheckout)?;
            let target = folder_key(git, place, fork.folder()).await?;
            if keys.contains(&target) {
                return Err(PutBackError::NoCheckout);
            }
            keys.push(target);
            Some(fork)
        } else {
            None
        };
        let locked = self.checkout_lock.acquire_all(keys).await;
        let held = match prepared {
            Some(held) => held,
            None => self.hold_plan(point).await,
        };
        let mut plan = held.plan?;
        if destination.is_none() && !plan.anchor_paths.is_empty() {
            return Err(PutBackError::NoCheckout);
        }
        if !plan.is_empty() {
            // A move or detach may have won the lock while selecting the checkout.
            if self.working_folder(point).await? != selected || !plan.matches_folder(&selected) {
                return Err(PutBackError::NoCheckout);
            }
            if destination.is_none() && point.compares_live_files() {
                plan.check_recovery_writers(&self.reads, point, RecoveryRead::Freeze)
                    .await?;
            }
        }
        Ok(Selection {
            _locked: locked,
            copies: held.copies,
            plan,
            fork,
        })
    }
}

impl FilePlan {
    fn is_empty(&self) -> bool {
        self.versions.is_empty() && !self.incomplete_anchor && self.omitted_mode.is_none()
    }

    fn matches_folder(&self, folder: &SessionWorkingFolder) -> bool {
        self.place == folder.place
            && folder.repository.as_ref().is_some_and(|repo| {
                Some(repo.repo_mount_id) == self.mount
                    && self.checkout_root.as_deref().map(Path::as_os_str)
                        == Some(repo.checkout().as_os_str())
            })
            && (self.bring_back
                || folder.working_folder.as_deref().map(Path::as_os_str)
                    == self.checkout.as_deref().map(Path::as_os_str))
    }

    pub(super) async fn restore_fork(
        mut self,
        git: &GitRunner,
        data: CaptureRoot,
        fork: ForkRestore,
        work: &OwnerFolderWork,
    ) -> Result<FilesPutBack, PutBackError> {
        if self.is_empty() {
            return Ok(FilesPutBack::Restored(Counts::default().outcome()));
        }
        let head = sidekicks_workspace::git::diff::checkout_head(git, None, fork.folder()).await?;
        let destination = self.verify_here(git, Some(fork), work).await?;
        let git = git.clone();
        let plan = self;
        Ok(work
            .run_blocking(move || {
                let mut batch = plan.prepare_here(&data, destination.as_ref())?;
                batch.head = head;
                let failures = plan
                    .publish(&git, &data, destination.as_ref(), &mut batch, None)
                    .unwrap_or_else(|error| vec![error.to_string()]);
                Ok::<_, io::Error>(batch.outcome(&plan, failures))
            })
            .await??)
    }

    /// Select candidates by the same decision before and after checkout verification.
    pub(in crate::checkpoints) fn fork_candidates(&self) -> impl Iterator<Item = &FilesystemPath> {
        self.versions
            .iter()
            .filter(|stored| matches!(self.action(&stored.version), FileAction::Restore(_)))
            .map(|stored| &stored.version.path)
    }

    /// Verify on the filesystem that owns the paths, once per distinct admission.
    /// A lost source excludes only the files whose versions depend on it.
    async fn verify_here(
        &mut self,
        git: &GitRunner,
        fork: Option<ForkRestore>,
        work: &OwnerFolderWork,
    ) -> Result<Option<(ForkRestore, ForkChanges)>, PutBackError> {
        let root = self
            .checkout_root
            .clone()
            .filter(|root| root.is_absolute())
            .ok_or(PutBackError::NoCheckout)?;
        let mut verified = HashSet::new();
        let mut budget = preparation::RETRY_BUDGET;
        for (index, checkout) in self.sources.iter().enumerate() {
            if checkout.place != self.place || checkout.source.checkout_root != root {
                continue;
            }
            let mut delays = preparation::DELAYS.into_iter();
            loop {
                match checkout.source.verify_bound(git, None).await {
                    Ok(()) => {
                        verified.insert(index);
                        break;
                    }
                    Err(error) if CheckoutSource::is_mismatch(&error) => break,
                    Err(error) => {
                        let Some(delay) = delays
                            .next()
                            .and_then(|ms| preparation::retry_delay(&error, &mut budget, ms))
                        else {
                            return Err(error.into());
                        };
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        self.origins.retain(|_, origins| {
            !origins.is_empty() && origins.iter().all(|index| verified.contains(index))
        });
        let destination = if let Some(fork) = fork {
            if fork.folder() == root || !fork.folder().is_absolute() {
                return Err(PutBackError::NoCheckout);
            }
            let requested = self
                .fork_candidates()
                .filter_map(|path| Path::new(path.as_str()).strip_prefix(&root).ok())
                .filter(|relative| is_checkout_path(relative))
                .map(Path::to_owned)
                .collect();
            // Only a fork reads the destination tree. Ordinary preflight
            // and every retry share this verifier without that large future.
            let changes = Box::pin(fork.changes(git, work, requested)).await?;
            Some((fork, changes))
        } else {
            if self.is_git && !self.origins.is_empty() {
                for path in unmerged_paths(git, None, &root, None).await? {
                    self.unmerged.insert(
                        checkout_path(None, &root, Path::new(&path))
                            .ok_or(DiffError::Incomplete)?,
                    );
                }
                self.protect_commits(git).await?;
            }
            None
        };
        Ok(destination)
    }

    async fn protect_commits(&mut self, git: &GitRunner) -> Result<(), PutBackError> {
        let root = self
            .checkout_root
            .as_deref()
            .ok_or(PutBackError::NoCheckout)?;
        for (before, after) in self.head_moves.drain(..) {
            for path in committed_paths(git, None, root, before.as_ref(), after.as_ref()).await? {
                self.branch_moved.insert(
                    checkout_path(None, root, Path::new(&path)).ok_or(DiffError::Incomplete)?,
                );
            }
        }
        Ok(())
    }

    fn action(&self, version: &CheckpointVersion) -> FileAction<'_> {
        if let CheckpointVersionContent::NotKept { reason } = version.content {
            return FileAction::Skip(match reason {
                NotKeptReason::TooLarge => SessionRestoreSkipReason::TooLarge,
                NotKeptReason::NoPlaceOnVolume => SessionRestoreSkipReason::NoPlaceOnVolume,
                NotKeptReason::SymbolicLink => SessionRestoreSkipReason::SymbolicLink,
                NotKeptReason::NotARegularFile => SessionRestoreSkipReason::NotARegularFile,
                NotKeptReason::Failed => return FileAction::Failed,
            });
        }
        if self.unmerged.contains(&version.path) {
            return FileAction::Skip(SessionRestoreSkipReason::Unmerged);
        }
        if self.branch_moved.contains(&version.path) {
            return FileAction::Skip(SessionRestoreSkipReason::BranchMovedByCommand);
        }
        if !self.anchor_paths.contains(&version.path)
            && matches!(
                self.after_images.get(&version.path),
                None | Some(AfterImage::Unverified | AfterImage::Large { shadow: None, .. })
            )
        {
            return FileAction::Skip(SessionRestoreSkipReason::ChangedSinceCapture);
        }
        if let Some(origins) = self.origins.get(&version.path)
            && !origins.is_empty()
            && self.checkout.as_ref().is_some_and(|folder| {
                is_contained_at(
                    self.place.as_ref(),
                    Path::new(version.path.as_str()),
                    folder,
                )
            })
        {
            return FileAction::Restore(origins);
        }
        FileAction::Skip(SessionRestoreSkipReason::DirectoryMoved)
    }

    fn shadow(&self, id: ShadowId) -> io::Result<&Shadow> {
        let shadow = self
            .shadows
            .get(&id)
            .ok_or_else(|| io::Error::other("The file's clone is missing"))?
            .as_ref()
            .map_err(|error| io::Error::other(error.clone()))?;
        if shadow.shadow_id != id {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(shadow)
    }

    fn open_clone<'a>(
        &'a self,
        data: &'a CaptureRoot,
        id: ShadowId,
    ) -> io::Result<SelectedClone<'a>> {
        ShadowFiles {
            data,
            session: self.session_id,
            volumes: &self.volumes,
        }
        .open(self.shadow(id)?)
    }
}

enum FileAction<'a> {
    Restore(&'a [usize]),
    Skip(SessionRestoreSkipReason),
    Failed,
}

/// Stream a clone into the destination while counting its lines.
pub(super) fn copy_counting_lines(
    image: &SelectedClone<'_>,
    file: &mut dyn Write,
) -> io::Result<u64> {
    let mut count = LineCount::default();
    image.copy_to(&mut CountedFile {
        file,
        count: &mut count,
    })?;
    Ok(count.lines())
}

struct CountedFile<'file> {
    file: &'file mut dyn Write,
    count: &'file mut LineCount,
}

impl Write for CountedFile<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.count.observe(&bytes[..written]);
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Default)]
struct Counts {
    files: u64,
    lines: u64,
    skipped: Vec<SessionRestoreSkippedFile>,
}

impl Counts {
    fn skip(&mut self, version: &CheckpointVersion, reason: SessionRestoreSkipReason) {
        self.skipped.push(SessionRestoreSkippedFile {
            path: version.path.clone(),
            reason,
        });
    }

    fn restored(&mut self, lines: u64) {
        self.files += 1;
        self.lines = self.lines.saturating_add(lines);
    }

    fn outcome(self) -> SessionRestoreFileOutcome {
        SessionRestoreFileOutcome {
            restored_file_count: SafeInt::new(self.files).expect("each file has a row"),
            restored_line_count: SafeInt::new(self.lines.min(MAX_SAFE_INTEGER))
                .expect("a bounded count"),
            skipped: self.skipped,
        }
    }
}

fn failure(reason: String) -> SessionRestoreFailure {
    SessionRestoreFailure {
        code: RefusalCode::SessionRestoreFailed,
        reason: NonEmptyText::new(reason).expect("a failed put-back names its cause"),
    }
}
