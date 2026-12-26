//! Restore the earliest recorded image in each path's reach or a saved turn for a fork.
//! Applying the same plan checks the live checkout again before touching each path.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::restore::{
    SessionRestoreAlsoChanged, SessionRestoreFailure, SessionRestoreFileOutcome,
    SessionRestorePreviewResponse, SessionRestoreSkipReason, SessionRestoreSkippedFile,
    SessionRestoreUncoveredWork,
};
use sidekicks_contracts::wire::integer::{MAX_SAFE_INTEGER, SafeInt};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::{
    HeldFolder, RegularFileChange, RegularFileOpen, ReplacementMode, file_facts_of, file_mode_of,
    open_regular_file, real_path, replace_regular_file_while,
};
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::session_storage_folder;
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
use sidekicks_workspace::git::worktree::creation::fork::{ForkChanges, ForkRestore, ForkWorktree};
use sidekicks_workspace::trust_envelope::is_contained_at;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};

use super::after_images::AfterImage;
use super::command_windows::versions::checkout_path;
use super::command_windows::{CommandWindowSettleError, CommandWindows};
use super::copies::{COPIES_LOCK, copies_folder};
use super::restore_cuts::FilesPutBack;
use super::schema::{CheckpointVersionContent, NotKeptReason};
use super::shadows::large_folder;
pub use super::store::files::HeldFilePlan;
use super::store::files::{CopyHold, FilePlan, FileRead, read_file_plan};
use super::store::shadows::{ShadowContent, ShadowId};
use super::store::{Checkpoint, CheckpointBoundary, CheckpointVersion};
use super::volume_folders::{VolumeFolderState, read_volume_folder_state, restored_clone_folder};
use crate::run::turn_capture::{LastRunSettled, LastRunUnreadError, TurnCapture};

mod fork;

/// The prepared reads for restore metadata, copies, coverage and a saved retry.
pub const RESTORE_STATEMENT_CAPACITY: usize = 21;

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
    /// The root of the sessions' own storage.
    pub data_folder: PathBuf,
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
            _copies: copies,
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
            plan.check_recovery_writers(&self.reads, point).await?;
        }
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
        response.commands_ran_after_point = plan.commands_ran_after_point;
        response.ignored_folders = plan.ignored_folders;
        response.also_changed_by = plan.also_changed_by;
        response.uncovered_work = plan.uncovered;
        if self.windows.has_failed_capture(point.session_id) {
            response
                .uncovered_work
                .push(SessionRestoreUncoveredWork::UnrecordedCommand {});
        }
    }

    /// Waits for the database writes of stopped command windows in the undo's reach.
    pub async fn capture_after(&self, point: &Checkpoint) -> Result<(), PutBackError> {
        self.windows.wait_for_closes(point).await?;
        Ok(())
    }

    /// Puts the files back to the session's checkout, or to a fork's checkout when supplied.
    pub async fn put_back(
        &self,
        point: &Checkpoint,
        destination: Option<(&ForkWorktree, HeldFilePlan)>,
        include_also_changed: &[SessionRestoreAlsoChanged],
        compared_files: &[Sha256Hex],
    ) -> FilesPutBack {
        match self
            .apply(point, destination, include_also_changed, compared_files)
            .await
        {
            Ok(result) => result,
            Err(error) => FilesPutBack::Failed(failure(error.to_string())),
        }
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

    async fn apply(
        &self,
        point: &Checkpoint,
        destination: Option<(&ForkWorktree, HeldFilePlan)>,
        include_also_changed: &[SessionRestoreAlsoChanged],
        compared_files: &[Sha256Hex],
    ) -> Result<FilesPutBack, PutBackError> {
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
        let _held = self.checkout_lock.acquire_all(keys).await;
        let held = match prepared {
            Some(held) => held,
            None => self.hold_plan(point).await,
        };
        let mut plan = held.plan?;
        if destination.is_none() && !plan.anchor_paths.is_empty() {
            return Err(PutBackError::NoCheckout);
        }
        if plan.versions.is_empty() && !plan.incomplete_anchor && plan.omitted_mode.is_none() {
            return Ok(FilesPutBack::Restored(Counts::default().outcome()));
        }
        let root = plan
            .checkout_root
            .as_deref()
            .ok_or(PutBackError::NoCheckout)?;
        let mount = plan.mount.ok_or(PutBackError::NoCheckout)?;
        // A move or detach may have won the lock while the plan was being read.
        let current = self.working_folder(point).await?;
        if current != selected
            || current.place != plan.place
            || !current.repository.as_ref().is_some_and(|repository| {
                repository.repo_mount_id == mount
                    && repository.checkout().as_os_str() == root.as_os_str()
            })
            || (!point.is_bring_back()
                && current.working_folder.as_deref().map(Path::as_os_str)
                    != plan.checkout.as_deref().map(Path::as_os_str))
        {
            return Err(PutBackError::NoCheckout);
        }
        if point.compares_live_files() {
            plan.check_recovery_writers(&self.reads, point).await?;
        }
        if destination.is_none() {
            plan.apply_consent(point, compared_files, include_also_changed);
        }
        if let Some(distribution) = sidekicks_workspace::wsl::distribution_place(place) {
            return Ok(super::distribution::restore(git, distribution, &plan, fork).await?);
        }
        plan.restore_here(git, self.data_folder.clone(), fork, &self.folder_work)
            .await
    }
}

impl FilePlan {
    /// Select candidates by the same decision before and after checkout verification.
    pub(in crate::checkpoints) fn fork_candidates(&self) -> impl Iterator<Item = &FilesystemPath> {
        self.versions
            .iter()
            .filter(|stored| matches!(self.action(&stored.version), FileAction::Restore(_)))
            .map(|stored| &stored.version.path)
    }

    /// Verify on the filesystem that owns the paths, once per distinct admission.
    /// A lost source excludes only the files whose versions depend on it.
    pub(in crate::checkpoints) async fn restore_here(
        mut self,
        git: &GitRunner,
        data_folder: PathBuf,
        fork: Option<ForkRestore>,
        work: &OwnerFolderWork,
    ) -> Result<FilesPutBack, PutBackError> {
        let root = self
            .checkout_root
            .clone()
            .filter(|root| root.is_absolute())
            .ok_or(PutBackError::NoCheckout)?;
        let mut verified = HashSet::new();
        for (index, checkout) in self.sources.iter().enumerate() {
            if checkout.place != self.place || checkout.source.checkout_root != root {
                continue;
            }
            match checkout.source.verify_bound(git, None).await {
                Ok(()) => {
                    verified.insert(index);
                }
                Err(error) => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a file's original checkout is no longer available"
                ),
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
            let changes = fork.changes(git, work, requested).await?;
            Some((fork, changes))
        } else {
            if self.is_git && !self.origins.is_empty() {
                let recorded = |path: String| {
                    checkout_path(None, &root, Path::new(&path)).ok_or(DiffError::Incomplete)
                };
                for path in unmerged_paths(git, None, &root, None).await? {
                    self.unmerged.insert(recorded(path)?);
                }
                for (before, after) in self.head_moves.drain(..) {
                    for path in
                        committed_paths(git, None, &root, before.as_ref(), after.as_ref()).await?
                    {
                        self.branch_moved.insert(recorded(path)?);
                    }
                }
            }
            None
        };
        Ok(work
            .run_blocking(move || self.restore(&data_folder, &root, destination.as_ref()))
            .await?)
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

    /// Applies this plan to the checked destination by paths relative to the original checkout.
    fn restore(
        &self,
        data_folder: &Path,
        source: &Path,
        fork: Option<&(ForkRestore, ForkChanges)>,
    ) -> FilesPutBack {
        let also_changed: HashSet<&FilesystemPath> = self
            .also_changed_by
            .iter()
            .flat_map(|other| &other.paths)
            .collect();
        let mut counts = Counts::default();
        let mut failures = Vec::new();
        if self.incomplete_anchor
            || self.omitted_mode.is_some_and(|mode| {
                fork.is_none_or(|(target, _)| !target.matches_creation_mode(mode))
            })
        {
            failures.push("Some files at this message could not be verified".to_owned());
        }
        for stored in &self.versions {
            let version = &stored.version;
            match self.action(version) {
                FileAction::Failed => failures.push(format!(
                    "{:?} (The file could not be captured)",
                    version.path.as_str()
                )),
                FileAction::Skip(reason) => counts.skip(version, reason),
                FileAction::Restore(_)
                    if fork.is_none() && also_changed.contains(&version.path) =>
                {
                    counts.skip(version, SessionRestoreSkipReason::AlsoChanged);
                }
                FileAction::Restore(origins) => {
                    match self.restore_path(data_folder, source, fork, version, origins) {
                        Ok(PathResult::Restored(lines)) => counts.restored(lines),
                        Ok(PathResult::Skipped(reason)) => counts.skip(version, reason),
                        Err(error) => {
                            failures.push(format!("{:?} ({error})", version.path.as_str()))
                        }
                    }
                }
            }
        }
        let outcome = counts.outcome();
        if failures.is_empty() {
            return FilesPutBack::Restored(outcome);
        }
        let failure = failure(failures.join("\n"));
        if outcome.restored_file_count == SafeInt::ZERO && outcome.skipped.is_empty() {
            FilesPutBack::Failed(failure)
        } else {
            FilesPutBack::Partial { outcome, failure }
        }
    }

    fn restore_path(
        &self,
        data_folder: &Path,
        source: &Path,
        fork: Option<&(ForkRestore, ForkChanges)>,
        version: &CheckpointVersion,
        origins: &[usize],
    ) -> io::Result<PathResult> {
        let moved = PathResult::Skipped(SessionRestoreSkipReason::DirectoryMoved);
        let target = fork.map_or(source, |(fork, _)| fork.folder());
        let recorded = Path::new(version.path.as_str());
        let Ok(relative) = recorded.strip_prefix(source) else {
            return Ok(moved);
        };
        let Some(parent) = relative.parent() else {
            return Ok(moved);
        };
        if !is_checkout_path(relative)
            || source.join(parent) != Path::new(version.parent_real_path.as_str())
            || !parents_stand(target, parent)?
        {
            return Ok(moved);
        }
        let require_original = || {
            for index in origins {
                let checkout = self.sources.get(*index).ok_or(io::ErrorKind::InvalidData)?;
                checkout.source.require_original()?;
            }
            if let Some((fork, _)) = fork {
                fork.require_original()?;
            }
            Ok::<_, io::Error>(())
        };
        require_original()?;
        if fork.is_some_and(|(_, changes)| changes.protects(relative)) {
            return Ok(PathResult::Skipped(
                SessionRestoreSkipReason::ChangedSinceCapture,
            ));
        }
        let path = target.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(entry) if entry.is_symlink() => {
                return Ok(PathResult::Skipped(SessionRestoreSkipReason::SymbolicLink));
            }
            Ok(entry) if !entry.is_file() => {
                return Ok(PathResult::Skipped(
                    SessionRestoreSkipReason::NotARegularFile,
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (current, original) = match open_regular_file(target, relative)? {
            RegularFileOpen::Gone => (AfterImage::Gone, None),
            RegularFileOpen::Link => {
                return Ok(PathResult::Skipped(SessionRestoreSkipReason::SymbolicLink));
            }
            RegularFileOpen::SpecialFile => {
                return Ok(PathResult::Skipped(
                    SessionRestoreSkipReason::NotARegularFile,
                ));
            }
            RegularFileOpen::Opened(file) => {
                let facts = file_facts_of(&file)?;
                if facts.link_count > 1 {
                    return Ok(PathResult::Skipped(SessionRestoreSkipReason::HardLink));
                }
                (AfterImage::of(&file)?, Some((file, facts)))
            }
        };
        let owner = session_storage_folder(data_folder, &self.session_id);
        let changed = PathResult::Skipped(SessionRestoreSkipReason::ChangedSinceCapture);
        let baseline = fork.map(|(_, changes)| {
            changes
                .original(relative)
                .map_or(AfterImage::Gone, |(digest, mode)| AfterImage::Regular {
                    digest: digest.clone(),
                    mode: *mode,
                })
        });
        let expected = baseline
            .as_ref()
            .or_else(|| self.after_images.get(&version.path));
        let satisfied = self.restored_lines(version, &current, expected, fork.is_some());
        let proof = match (&current, expected) {
            (AfterImage::Unverified, _) => return Ok(changed),
            (
                AfterImage::Large { facts, mode, .. },
                Some(AfterImage::Large {
                    facts: seen,
                    mode: permissions,
                    shadow: Some(id),
                }),
            ) if facts == seen && mode == permissions && source == target => {
                Some(self.open_clone(data_folder, &owner, *id)?)
            }
            // A fresh fork has no saved clone of its own current large file.
            (AfterImage::Large { .. }, _) => return Ok(changed),
            _ if satisfied.is_none() && expected != Some(&current) => return Ok(changed),
            _ => None,
        };
        // Opening and copying a saved image can take time. Check the target again
        // before removing it or committing the replacement.
        let check_current = || -> io::Result<RegularFileChange> {
            match (open_regular_file(target, relative)?, original.as_ref()) {
                (RegularFileOpen::Gone, None) => {
                    require_original()?;
                    Ok(RegularFileChange::Create)
                }
                (RegularFileOpen::Opened(file), Some((held, facts)))
                    if file_facts_of(&file)? == *facts
                        && AfterImage::of(&file)? == current
                        && match &proof {
                            Some(clone) => sidekicks_std::file::same_contents(&file, clone)?,
                            None => true,
                        } =>
                {
                    require_original()?;
                    if file_facts_of(held)? == *facts
                        && matches!(open_regular_file(target, relative)?,
                            RegularFileOpen::Opened(named) if file_facts_of(&named)? == *facts)
                    {
                        Ok(RegularFileChange::Replace)
                    } else {
                        Ok(RegularFileChange::Skip)
                    }
                }
                _ => Ok(RegularFileChange::Skip),
            }
        };
        if let Some(lines) = satisfied {
            return Ok(if check_current()? == RegularFileChange::Skip {
                changed
            } else {
                PathResult::Restored(lines)
            });
        }
        let lines = match &version.content {
            CheckpointVersionContent::Created => {
                if let Some((file, _)) = &original {
                    let folder = target.join(parent);
                    let name = Path::new(relative.file_name().expect("a checked file path"));
                    let held = HeldFolder::open(&folder)?;
                    if !held.remove_regular_file_while(&folder, name, file, || {
                        Ok(check_current()? == RegularFileChange::Replace)
                    })? {
                        return Ok(changed);
                    }
                } else if check_current()? != RegularFileChange::Create {
                    return Ok(changed);
                }
                0
            }
            CheckpointVersionContent::NotKept { .. } => {
                return Err(io::Error::other("The file could not be captured"));
            }
            CheckpointVersionContent::Copy {
                hash,
                mode,
                line_count,
            } => {
                let mut copy = open_image(&copies_folder(&owner), hash.as_str())?;
                if !replace_regular_file_while(
                    target,
                    relative,
                    ReplacementMode::Exact(*mode),
                    |file| {
                        let digest = copy_with_sha256(&mut copy, file, |_| {})?;
                        if base16ct::lower::encode_string(&digest) != hash.as_str() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "The saved file is damaged",
                            ));
                        }
                        Ok(())
                    },
                    check_current,
                )? {
                    return Ok(changed);
                }
                *line_count
            }
            CheckpointVersionContent::Shadow {
                shadow_id,
                line_count,
            } => {
                let mut image = self.open_clone(data_folder, &owner, *shadow_id)?;
                let mut lines = *line_count;
                if !replace_regular_file_while(
                    target,
                    relative,
                    ReplacementMode::Exact(file_mode_of(&image)?),
                    |file| {
                        if lines.is_some() {
                            io::copy(&mut image, file)?;
                        } else {
                            lines = Some(copy_counting_lines(&mut image, file)?);
                        }
                        Ok(())
                    },
                    check_current,
                )? {
                    return Ok(changed);
                }
                lines.expect("the image was copied and counted")
            }
        };
        Ok(PathResult::Restored(lines))
    }

    fn open_clone(&self, data_folder: &Path, owner: &Path, id: ShadowId) -> io::Result<File> {
        let shadow = self
            .shadows
            .get(&id)
            .ok_or_else(|| io::Error::other("The file's clone is missing"))?
            .as_ref()
            .map_err(|error| io::Error::other(error.clone()))?;
        let ShadowContent::Cloned {
            clone_path,
            volume_id,
        } = &shadow.content
        else {
            return Err(io::Error::other("The file could not be cloned"));
        };
        let name = id.text();
        let mut folder = large_folder(owner);
        if let Some(volume) = volume_id {
            let place = self.volumes.iter().find(|place| {
                &place.volume_id == volume
                    && Path::new(place.folder.as_str()).join(name.as_str())
                        == Path::new(clone_path.as_str())
            });
            if let Some(place) = place
                && matches!(
                    read_volume_folder_state(place)?,
                    VolumeFolderState::Mounted { is_present: true }
                )
            {
                folder = PathBuf::from(place.folder.as_str());
            } else {
                folder = restored_clone_folder(data_folder, &self.session_id, volume);
            }
        }
        let file = open_image(&folder, name.as_str())?;
        if let Some(facts) = &shadow.facts
            && file.metadata()?.len() != facts.size
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The saved clone is damaged",
            ));
        }
        Ok(file)
    }
}

enum FileAction<'a> {
    Restore(&'a [usize]),
    Skip(SessionRestoreSkipReason),
    Failed,
}

enum PathResult {
    Restored(u64),
    Skipped(SessionRestoreSkipReason),
}

fn parents_stand(target: &Path, parent: &Path) -> io::Result<bool> {
    let mut path = target.to_path_buf();
    for part in parent {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(entry) if !entry.is_dir() || entry.is_symlink() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        }
    }
    Ok(real_path(&path)? == path)
}

fn open_image(folder: &Path, name: &str) -> io::Result<File> {
    match open_regular_file(folder, Path::new(name))? {
        RegularFileOpen::Opened(file) => Ok(file),
        RegularFileOpen::Link | RegularFileOpen::Gone | RegularFileOpen::SpecialFile => Err(
            io::Error::other("The saved file is missing or no longer a regular file"),
        ),
    }
}

/// Counts the clone a command actually changed, once, without reading the working copy again.
pub(super) fn clone_lines(path: &Path, id: ShadowId) -> io::Result<u64> {
    let folder = path
        .parent()
        .ok_or_else(|| io::Error::other("The clone has no folder"))?;
    let mut image = open_image(folder, id.text().as_str())?;
    copy_counting_lines(&mut image, &mut io::sink())
}

fn copy_counting_lines(image: &mut File, file: &mut dyn Write) -> io::Result<u64> {
    let mut count = LineCount::default();
    io::copy(
        image,
        &mut CountedFile {
            file,
            count: &mut count,
        },
    )?;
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
