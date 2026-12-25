//! File restoration from the earliest image in each path's reach. Preview reads only rows.
//! Applying the same plan checks the live checkout again before touching each path.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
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
    RegularFileChange, RegularFileOpen, ReplacementMode, file_facts_of, file_mode_of,
    open_regular_file, real_path, remove_regular_file, replace_regular_file_while,
};
use sidekicks_std::file::hashing_copy::copy_with_sha256;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_workspace::git::diff::working::{committed_paths, unmerged_paths};
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use sidekicks_workspace::working_folder::WorkingFolderReadError;

use super::after_images::AfterImage;
use super::command_windows::{CommandWindowSettleError, CommandWindows};
use super::copies::{COPIES_LOCK, copies_folder};
use super::restore_cuts::FilesPutBack;
use super::schema::CheckpointVersionContent;
use super::shadows::large_folder;
use super::store::files::{FilePlan, read_file_plan};
use super::store::shadows::{ShadowContent, ShadowId};
use super::store::{Checkpoint, CheckpointBoundary, CheckpointVersion};
use super::volume_folders::{VolumeFolderState, read_volume_folder_state, restored_clone_folder};
use crate::run::turn_capture::{LastRunSettled, LastRunUnreadError, TurnCapture};

/// The prepared reads for restore metadata, copies, coverage and a saved retry.
pub const RESTORE_STATEMENT_CAPACITY: usize = 20;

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
    /// Adds file counts, skips and capture gaps. Provider-only work needs a fresh comparison.
    pub async fn preview(
        &self,
        point: &Checkpoint,
        response: &mut SessionRestorePreviewResponse,
        read_bound: i64,
    ) -> Result<(), PutBackError> {
        let settled = self.turn_capture.wait_for_last_run().await?;
        let _copies = if matches!(
            point.boundary,
            CheckpointBoundary::AfterTurn { .. } | CheckpointBoundary::Start
        ) {
            Some(COPIES_LOCK.read(point.session_id).await)
        } else {
            None
        };
        let plan = self.read(point, Some((settled, read_bound))).await?;
        let mut counts = Counts::default();
        response.compared_files = plan.comparisons(point).map(|(_, digest)| digest).collect();
        for stored in &plan.versions {
            let version = &stored.version;
            if let Some(reason) = plan.skip(version) {
                counts.skip(version, reason);
            } else {
                match &version.content {
                    CheckpointVersionContent::Copy { line_count, .. } => {
                        counts.restored(*line_count);
                    }
                    CheckpointVersionContent::Shadow { line_count, .. } => {
                        counts.restored(line_count.unwrap_or_default());
                    }
                    CheckpointVersionContent::Created => counts.restored(0),
                    CheckpointVersionContent::NotKept { .. } => {}
                }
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
        Ok(())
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
        destination: Option<PathBuf>,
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
    ) -> Result<FilePlan, PutBackError> {
        if matches!(
            point.boundary,
            CheckpointBoundary::AfterTurn { .. } | CheckpointBoundary::Start
        ) {
            return self
                .windows
                .read_turn_plan(point, self.turn_capture.snapshots())
                .await;
        }
        let point = point.clone();
        let windows = Arc::clone(&self.windows);
        self.reads
            .read(ReadLength::Long, move |reader| {
                let preview = preview.map(|(settled, bound)| (settled, bound, windows.as_ref()));
                read_file_plan(reader, &point, preview)
            })
            .await
    }

    async fn apply(
        &self,
        point: &Checkpoint,
        destination: Option<PathBuf>,
        include_also_changed: &[SessionRestoreAlsoChanged],
        compared_files: &[Sha256Hex],
    ) -> Result<FilesPutBack, PutBackError> {
        let _copies = COPIES_LOCK.read(point.session_id).await;
        let mut plan = self.read(point, None).await?;
        if destination.is_none() {
            let compared: HashSet<_> = compared_files.iter().collect();
            let stale: Vec<_> = plan
                .comparisons(point)
                .filter(|(_, digest)| !compared.contains(digest))
                .map(|(path, _)| path.clone())
                .collect();
            for path in stale {
                plan.after_images.insert(path, AfterImage::Unverified);
            }
        }
        // Approval is bound to the session and path the preview actually named.
        let approved: HashSet<_> = include_also_changed
            .iter()
            .flat_map(|other| other.paths.iter().map(|path| (other.session_id, path)))
            .collect();
        for other in &mut plan.also_changed_by {
            other
                .paths
                .retain(|path| !approved.contains(&(other.session_id, path)));
        }
        // A fork writes a fresh checkout and never removes work from the original.
        let is_fork = destination.is_some();
        if plan.versions.is_empty() {
            return Ok(FilesPutBack::Restored(Counts::default().outcome()));
        }
        let checkout = destination
            .as_ref()
            .and(plan.checkout_root.as_ref())
            .or(plan.checkout.as_ref())
            .cloned()
            .ok_or(PutBackError::NoCheckout)?;
        let destination = destination.unwrap_or_else(|| checkout.clone());
        let git = self.turn_capture.snapshots().packing().git();
        let root = if is_fork {
            &destination
        } else {
            plan.checkout_root.as_ref().unwrap_or(&destination)
        };
        let key =
            sidekicks_workspace::folder::canonical_path::folder_key(git, plan.place.as_ref(), root)
                .await?;
        let _held = self.checkout_lock.acquire(key).await;
        if plan.is_git && !is_fork {
            let place = plan.place.as_ref();
            let recorded = |path: String| {
                let full = path.split('/').fold(root.clone(), |folder, part| {
                    sidekicks_workspace::wsl::join(place, &folder, part)
                });
                FilesystemPath::new(full.to_string_lossy().into_owned())
                    .map_err(sidekicks_workspace::git::diff::DiffError::from)
            };
            for path in unmerged_paths(git, place, root, None).await? {
                plan.unmerged.insert(recorded(path)?);
            }
            for (before, after) in plan.head_moves.drain(..) {
                for path in
                    committed_paths(git, place, root, before.as_ref(), after.as_ref()).await?
                {
                    plan.branch_moved.insert(recorded(path)?);
                }
            }
        }
        if let Some(place) = sidekicks_workspace::wsl::distribution_place(plan.place.as_ref()) {
            return Ok(super::distribution::restore(
                git,
                place,
                &plan,
                checkout,
                destination,
                is_fork,
            )
            .await?);
        }
        let data_folder = self.data_folder.clone();
        self.folder_work
            .run_blocking(move || {
                let source = real_path(&checkout)?;
                let target = real_path(&destination)?;
                Ok(plan.restore(&data_folder, &source, &target, is_fork))
            })
            .await?
    }
}

impl FilePlan {
    // A normal session uses its stored after-images. A recovery compares the live
    // folder, and another session may have written the same path again since preview.
    fn comparisons<'plan>(
        &'plan self,
        point: &'plan Checkpoint,
    ) -> impl Iterator<Item = (&'plan FilesystemPath, Sha256Hex)> {
        let recovery = matches!(
            point.boundary,
            CheckpointBoundary::AfterTurn { .. } | CheckpointBoundary::Start
        );
        let shared: HashSet<_> = self
            .also_changed_by
            .iter()
            .flat_map(|row| &row.paths)
            .collect();
        self.versions.iter().filter_map(move |stored| {
            let path = &stored.version.path;
            if !recovery && !shared.contains(path) {
                return None;
            }
            let image = self.after_images.get(path)?;
            Some((path, image.comparison(&point.checkpoint_id, path)))
        })
    }

    fn skip(&self, version: &CheckpointVersion) -> Option<SessionRestoreSkipReason> {
        if self.unmerged.contains(&version.path) {
            return Some(SessionRestoreSkipReason::Unmerged);
        }
        if self.branch_moved.contains(&version.path) {
            return Some(SessionRestoreSkipReason::BranchMovedByCommand);
        }
        if let CheckpointVersionContent::NotKept { reason } = version.content {
            return reason.skip_reason();
        }
        if matches!(
            self.after_images.get(&version.path),
            None | Some(AfterImage::Unverified | AfterImage::Large { shadow: None, .. })
        ) {
            return Some(SessionRestoreSkipReason::ChangedSinceCapture);
        }
        None
    }

    /// Applies this plan to the checked destination by paths relative to the original checkout.
    pub(in crate::checkpoints) fn restore(
        &self,
        data_folder: &Path,
        source: &Path,
        target: &Path,
        is_fork: bool,
    ) -> FilesPutBack {
        let also_changed: HashSet<&FilesystemPath> = self
            .also_changed_by
            .iter()
            .flat_map(|other| &other.paths)
            .collect();
        let mut counts = Counts::default();
        let mut failures = Vec::new();
        for stored in &self.versions {
            let version = &stored.version;
            if let Some(reason) = self.skip(version) {
                counts.skip(version, reason);
            } else if !is_fork && also_changed.contains(&version.path) {
                counts.skip(version, SessionRestoreSkipReason::AlsoChanged);
            } else {
                match self.restore_path(data_folder, source, target, version) {
                    Ok(PathResult::Restored(lines)) => counts.restored(lines),
                    Ok(PathResult::Skipped(reason)) => counts.skip(version, reason),
                    Err(error) => failures.push(format!("{} ({error})", version.path.as_str())),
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
        target: &Path,
        version: &CheckpointVersion,
    ) -> io::Result<PathResult> {
        let moved = PathResult::Skipped(SessionRestoreSkipReason::DirectoryMoved);
        let recorded = Path::new(version.path.as_str());
        let Ok(relative) = recorded.strip_prefix(source) else {
            return Ok(moved);
        };
        let Some(parent) = relative.parent() else {
            return Ok(moved);
        };
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
            || source.join(parent) != Path::new(version.parent_real_path.as_str())
            || !parents_stand(target, parent)?
        {
            return Ok(moved);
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
        let expected = self.after_images.get(&version.path);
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
            _ if source == target && expected != Some(&current) => return Ok(changed),
            _ => None,
        };
        // Opening and copying a saved image can take time. Check the target again
        // before removing it or committing the replacement.
        let was_present = current != AfterImage::Gone;
        let check_current = move || -> io::Result<RegularFileChange> {
            match (open_regular_file(target, relative)?, original) {
                (RegularFileOpen::Gone, None) => Ok(RegularFileChange::Create),
                (RegularFileOpen::Opened(file), Some((held, facts)))
                    if file_facts_of(&file)? == facts
                        && AfterImage::of(&file)? == current
                        && match &proof {
                            Some(clone) => sidekicks_std::file::same_contents(&file, clone)?,
                            None => true,
                        }
                        && file_facts_of(&held)? == facts
                        && matches!(open_regular_file(target, relative)?,
                            RegularFileOpen::Opened(named) if file_facts_of(&named)? == facts) =>
                {
                    Ok(RegularFileChange::Replace)
                }
                _ => Ok(RegularFileChange::Skip),
            }
        };
        let lines = match &version.content {
            CheckpointVersionContent::Created => {
                if check_current()? == RegularFileChange::Skip {
                    return Ok(changed);
                }
                if was_present {
                    remove_regular_file(target, relative)?;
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
