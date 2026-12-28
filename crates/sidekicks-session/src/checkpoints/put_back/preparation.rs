//! Bind a restore to the files found before the cut. A later check can refuse
//! that decision, never expand it to new paths or different saved images.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::restore::SessionRestoreSkipReason as Skip;
use sidekicks_platforms::{
    DirectoryIdentity, FileFacts, HeldFolder, RegularFileOpen, file_facts_of, file_mode_of,
    is_resource_busy, open_regular_file, real_path,
};
use sidekicks_std::file::{checked_file_digest, same_contents};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_workspace::git::is_checkout_path;

use super::progress::{Batch, PathState};
use super::{
    AfterImage, CaptureRoot, CheckpointVersion, CheckpointVersionContent, FileAction, FilePlan,
    ForkChanges, ForkRestore, copy_counting_lines,
};
use crate::checkpoints::copies::copies_folder;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Eligible {
    parent: DirectoryIdentity,
    missing: usize,
    pub(super) original: Option<Proof>,
    pub(super) saved: Option<Proof>,
    expected: AfterImage,
    after_clone: Option<Proof>,
    pub(super) lines: u64,
    pub(super) mode: u32,
    pub(super) satisfied: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Proof {
    pub(super) facts: FileFacts,
    pub(super) created: Option<SystemTime>,
}

impl Proof {
    pub(super) fn read(file: &File) -> io::Result<Self> {
        let created = match file.metadata()?.created() {
            Ok(time) => Some(time),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => None,
            Err(error) => return Err(error),
        };
        let facts = file_facts_of(file)?;
        if facts.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self { facts, created })
    }

    // Only the status time may change during an exclusive rename.
    pub(super) fn moved(&self, mut current: Self) -> bool {
        current.facts.changed = self.facts.changed;
        current == *self
    }

    // A persistent creation time can distinguish an in-place edit from inode reuse.
    pub(super) fn identifies(&self, current: Self) -> bool {
        self.moved(current)
            || (self.created.is_some()
                && self.created == current.created
                && self.facts.identity == current.facts.identity)
    }
}

impl Eligible {
    // Returning a claim changes ctime. No other evidence can be revised.
    pub(super) fn returned(&mut self, proof: Option<Proof>) -> io::Result<()> {
        match (self.original, proof) {
            (None, None) => {}
            (Some(before), Some(after)) if before.moved(after) => {
                self.original = Some(after);
                if let AfterImage::Large { facts, .. } = &mut self.expected {
                    *facts = after.facts;
                }
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        Ok(())
    }
}

pub(super) struct PathWork<'a> {
    pub(super) plan: &'a FilePlan,
    pub(super) data: &'a CaptureRoot,
    pub(super) version: &'a CheckpointVersion,
    pub(super) target: &'a Path,
    pub(super) relative: &'a Path,
    pub(super) folder: PathBuf,
    pub(super) name: &'a Path,
    origins: &'a [usize],
    fork: Option<&'a (ForkRestore, ForkChanges)>,
}

// Bound both the number of attempts for a locked path and the total
// additional waiting for a checkout containing many locked files.
pub(super) const RETRY_BUDGET: Duration = Duration::from_secs(2);
pub(super) const DELAYS: [u64; 3] = [50, 150, 350];

pub(super) fn retry_delay(
    error: &io::Error,
    budget: &mut Duration,
    delay: u64,
) -> Option<Duration> {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(error) = current.downcast_ref::<io::Error>()
            && (is_resource_busy(error) || error.kind() == io::ErrorKind::WouldBlock)
        {
            let wait = Duration::from_millis(delay);
            *budget = budget.checked_sub(wait)?;
            return Some(wait);
        }
        cause = current.source();
    }
    None
}

pub(super) fn retry_busy<T>(
    budget: &mut Duration,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    for delay in DELAYS {
        match attempt() {
            Err(error) => {
                let Some(wait) = retry_delay(&error, budget, delay) else {
                    return Err(error);
                };
                std::thread::sleep(wait);
            }
            result => return result,
        }
    }
    attempt()
}

impl FilePlan {
    pub(super) fn prepare_here(
        &self,
        data: &CaptureRoot,
        fork: Option<&(ForkRestore, ForkChanges)>,
    ) -> io::Result<Batch> {
        data.verify()?;
        let incomplete = self.incomplete_anchor
            || self.omitted_mode.is_some_and(|mode| {
                fork.is_none_or(|(target, _)| !target.matches_creation_mode(mode))
            });
        if incomplete && fork.is_none() {
            return Err(io::Error::other(
                "Some files at this message could not be verified.",
            ));
        }
        let excluded = self.excluded_paths();
        let mut paths = Vec::with_capacity(self.versions.len());
        let mut seen = HashSet::new();
        let mut budget = RETRY_BUDGET;
        for stored in &self.versions {
            let version = &stored.version;
            if !seen.insert(&version.path) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let reading = retry_busy(&mut budget, || {
                match self.select_path(data, version, fork, &excluded)? {
                    Ok(work) => work.inspect(),
                    Err(reason) => Ok(PathState::Skipped(reason)),
                }
            });
            match reading {
                Ok(state) => paths.push(state),
                Err(error) => {
                    let reason = format!("{:?} ({error})", version.path.as_str());
                    if fork.is_none() {
                        return Err(io::Error::new(error.kind(), reason));
                    }
                    paths.push(PathState::Failed(reason));
                }
            }
        }
        data.verify()?;
        Ok(Batch {
            paths,
            incomplete,
            head: None,
        })
    }

    pub(in crate::checkpoints) fn excluded_paths(&self) -> HashSet<&FilesystemPath> {
        self.also_changed_by
            .iter()
            .flat_map(|other| &other.paths)
            .collect()
    }

    pub(super) fn select_path<'a>(
        &'a self,
        data: &'a CaptureRoot,
        version: &'a CheckpointVersion,
        fork: Option<&'a (ForkRestore, ForkChanges)>,
        excluded: &HashSet<&FilesystemPath>,
    ) -> io::Result<Result<PathWork<'a>, Skip>> {
        let origins = match self.action(version) {
            FileAction::Failed => return Err(io::Error::other("The file could not be captured.")),
            FileAction::Skip(reason) => return Ok(Err(reason)),
            FileAction::Restore(origins) => origins,
        };
        if fork.is_none() && excluded.contains(&version.path) {
            return Ok(Err(Skip::AlsoChanged));
        }
        let root = self
            .checkout_root
            .as_deref()
            .ok_or(io::ErrorKind::InvalidData)?;
        let target = fork.map_or(root, |(fork, _)| fork.folder());
        let Ok(relative) = Path::new(version.path.as_str()).strip_prefix(root) else {
            return Ok(Err(Skip::DirectoryMoved));
        };
        let Some(parent) = relative.parent() else {
            return Ok(Err(Skip::DirectoryMoved));
        };
        if !is_checkout_path(relative)
            || root.join(parent) != Path::new(version.parent_real_path.as_str())
            || !parents_stand(target, parent)?
        {
            return Ok(Err(Skip::DirectoryMoved));
        }
        if fork.is_some_and(|(_, changes)| changes.protects(relative)) {
            return Ok(Err(Skip::ChangedSinceCapture));
        }
        let work = PathWork {
            plan: self,
            data,
            version,
            target,
            relative,
            origins,
            fork,
            folder: target.join(parent),
            name: Path::new(relative.file_name().ok_or(io::ErrorKind::InvalidData)?),
        };
        work.require_original()?;
        Ok(Ok(work))
    }
}

impl PathWork<'_> {
    pub(super) fn require_original(&self) -> io::Result<()> {
        self.data.verify_binding()?;
        self.require_checkout()
    }

    // Returning the same unpublished file to its vacant name needs only
    // checkout authority. No captured bytes participate in that rename.
    pub(super) fn require_checkout(&self) -> io::Result<()> {
        for index in self.origins {
            let checkout = self
                .plan
                .sources
                .get(*index)
                .ok_or(io::ErrorKind::InvalidData)?;
            checkout.source.require_original()?;
        }
        if let Some((fork, _)) = self.fork {
            fork.require_original()?;
        }
        Ok(())
    }

    fn inspect(&self) -> io::Result<PathState> {
        if !self.plan.matches_links(self.data, &self.version.path) {
            return Ok(PathState::Skipped(Skip::ChangedSinceCapture));
        }
        // On Windows an ordinary read open of a directory can be denied.
        // Classify it without following links before the checked file open.
        match fs::symlink_metadata(self.folder.join(self.name)) {
            Ok(entry) if entry.is_symlink() => return Ok(PathState::Skipped(Skip::SymbolicLink)),
            Ok(entry) if !entry.is_file() => return Ok(PathState::Skipped(Skip::NotARegularFile)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (current, original) = match open_regular_file(self.target, self.relative)? {
            RegularFileOpen::Gone => (AfterImage::Gone, None),
            RegularFileOpen::Link => return Ok(PathState::Skipped(Skip::SymbolicLink)),
            RegularFileOpen::SpecialFile => return Ok(PathState::Skipped(Skip::NotARegularFile)),
            RegularFileOpen::Opened(file) => {
                if file_facts_of(&file)?.link_count != 1 {
                    return Ok(PathState::Skipped(Skip::HardLink));
                }
                let proof = Proof::read(&file)?;
                let current = AfterImage::of(&file)?;
                if Proof::read(&file)? != proof {
                    return Ok(PathState::Skipped(Skip::ChangedSinceCapture));
                }
                (current, Some(proof))
            }
        };
        let baseline = self.fork.map(|(_, changes)| {
            changes
                .original(self.relative)
                .map_or(AfterImage::Gone, |(digest, mode)| AfterImage::Regular {
                    digest: digest.clone(),
                    mode: *mode,
                })
        });
        let expected = baseline
            .as_ref()
            .or_else(|| self.plan.after_images.get(&self.version.path));
        let satisfied =
            self.plan
                .restored_lines(self.version, &current, expected, self.fork.is_some());
        let expected = if satisfied.is_some() {
            current
        } else {
            let Some(expected) = expected else {
                return Ok(PathState::Skipped(Skip::ChangedSinceCapture));
            };
            expected.clone()
        };
        let (parent, missing) = self.parent_proof()?;
        let after_clone = match &expected {
            AfterImage::Large {
                shadow: Some(id), ..
            } => Some(Proof::read(&self.plan.open_clone(self.data, *id)?.file)?),
            AfterImage::Large { shadow: None, .. }
            | AfterImage::Gone
            | AfterImage::Regular { .. }
            | AfterImage::RestoredPatch
            | AfterImage::Unverified => None,
        };
        let mut eligible = Eligible {
            after_clone,
            parent,
            missing,
            original,
            expected,
            saved: None,
            lines: 0,
            mode: 0,
            satisfied: satisfied.is_some(),
        };
        if !self.matches_original(&eligible, self.name, false)? {
            return Ok(PathState::Skipped(Skip::ChangedSinceCapture));
        }
        let (saved, lines, mode) = match &self.version.content {
            CheckpointVersionContent::Created => (None, 0, 0),
            CheckpointVersionContent::Copy {
                mode, line_count, ..
            } => {
                let file = self.saved_file()?;
                (Some(Proof::read(&file)?), *line_count, *mode)
            }
            CheckpointVersionContent::Shadow {
                shadow_id,
                line_count,
            } => {
                let image = self.plan.open_clone(self.data, *shadow_id)?;
                let proof = Proof::read(&image.file)?;
                // A cached count is no proof that the clone is still readable.
                let lines = copy_counting_lines(&image, &mut io::sink())?;
                if line_count.is_some_and(|cached| cached != lines) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                image.verify()?;
                (Some(proof), lines, file_mode_of(&image.file)?)
            }
            CheckpointVersionContent::NotKept { .. } => {
                return Err(io::ErrorKind::InvalidData.into());
            }
        };
        if !eligible.satisfied && (saved.is_some() || original.is_some()) {
            let (path, folder) = self.selected_parent(&eligible)?;
            let file = if let Some(expected) = original {
                let (file, _) = folder
                    .open_isolated_file(path, self.name)?
                    .ok_or(io::ErrorKind::NotFound)?;
                if Proof::read(&file)? != expected {
                    return Ok(PathState::Skipped(Skip::ChangedSinceCapture));
                }
                Some(file)
            } else {
                None
            };
            folder.check_copy_access(
                path,
                file.as_ref().map(|file| (self.name, file)),
                missing != 0,
            )?;
            folder.require_identity(path, eligible.parent)?;
        }
        eligible.saved = saved;
        eligible.lines = lines;
        eligible.mode = mode;
        self.require_original()?;
        Ok(PathState::Pending(Box::new(eligible), None))
    }

    pub(super) fn saved_file(&self) -> io::Result<File> {
        match &self.version.content {
            CheckpointVersionContent::Copy { hash, .. } => {
                let owner = session_storage_folder(self.data.path(), &self.plan.session_id);
                let folder = copies_folder(&owner);
                let parent = self.data.open_folder(&folder)?;
                let name = Path::new(hash.as_str());
                let (mut file, facts) = parent
                    .open_isolated_file(&folder, name)?
                    .ok_or(io::ErrorKind::NotFound)?;
                parent.verify_record_target(&folder, name, Some(&file))?;
                if checked_file_digest(&file, facts, file_mode_of(&file)?)?.as_deref()
                    != Some(hash.as_str())
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "The saved file is damaged.",
                    ));
                }
                std::io::Seek::rewind(&mut file)?;
                Ok(file)
            }
            CheckpointVersionContent::Shadow { shadow_id, .. } => {
                Ok(self.plan.open_clone(self.data, *shadow_id)?.file)
            }
            CheckpointVersionContent::Created | CheckpointVersionContent::NotKept { .. } => {
                Err(io::ErrorKind::InvalidData.into())
            }
        }
    }

    fn parent_proof(&self) -> io::Result<(DirectoryIdentity, usize)> {
        for (missing, directory) in self.folder.ancestors().enumerate() {
            if !directory.starts_with(self.target) {
                break;
            }
            match DirectoryIdentity::read(directory) {
                Ok(identity) => {
                    HeldFolder::open_stored(self.target, directory)?
                        .require_identity(directory, identity)?;
                    return Ok((identity, missing));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::NotFound.into())
    }

    pub(super) fn selected_parent(&self, eligible: &Eligible) -> io::Result<(&Path, HeldFolder)> {
        let path = self
            .folder
            .ancestors()
            .nth(eligible.missing)
            .filter(|path| path.starts_with(self.target))
            .ok_or(io::ErrorKind::InvalidData)?;
        let parent = HeldFolder::open_stored(self.target, path)?;
        parent.require_identity(path, eligible.parent)?;
        Ok((path, parent))
    }

    pub(super) fn destination(&self, eligible: &Eligible) -> io::Result<HeldFolder> {
        let (path, mut parent) = self.selected_parent(eligible)?;
        let mut path = path.to_owned();
        let remaining = self.folder.strip_prefix(&path).map_err(io::Error::other)?;
        for name in remaining {
            self.require_original()?;
            let child = path.join(name);
            parent = match parent.create_held_child(&path, name) {
                Ok(created) => {
                    parent.flush(&path)?;
                    created
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    HeldFolder::open_stored(self.target, &child)?
                }
                Err(error) => return Err(error),
            };
            path = child;
        }
        parent.require_named_entry(&self.folder)?;
        Ok(parent)
    }

    pub(super) fn matches_original(
        &self,
        eligible: &Eligible,
        name: &Path,
        moved: bool,
    ) -> io::Result<bool> {
        let relative = self.relative.with_file_name(name);
        let file = match open_regular_file(self.target, &relative)? {
            RegularFileOpen::Gone => {
                return Ok(eligible.original.is_none() && eligible.expected == AfterImage::Gone);
            }
            RegularFileOpen::Opened(file) => file,
            RegularFileOpen::Link | RegularFileOpen::SpecialFile => return Ok(false),
        };
        self.matches_file(eligible, &file, moved)
    }

    pub(super) fn matches_file(
        &self,
        eligible: &Eligible,
        file: &File,
        moved: bool,
    ) -> io::Result<bool> {
        let Some(previous) = eligible.original else {
            return Ok(false);
        };
        if file_facts_of(file)?.link_count != 1 {
            return Ok(false);
        }
        let proof = Proof::read(file)?;
        if !(if moved {
            previous.moved(proof)
        } else {
            proof == previous
        }) {
            return Ok(false);
        }
        let matches = match &eligible.expected {
            AfterImage::Regular { .. } => AfterImage::of(file)? == eligible.expected,
            AfterImage::Large {
                facts,
                mode,
                shadow: Some(id),
            } if self.fork.is_none()
                && *facts == previous.facts
                && *mode == file_mode_of(file)? =>
            {
                let clone = self.plan.open_clone(self.data, *id)?;
                let same = Some(Proof::read(&clone.file)?) == eligible.after_clone
                    && same_contents(file, &clone.file)?;
                clone.verify()?;
                same
            }
            AfterImage::Gone
            | AfterImage::Large { .. }
            | AfterImage::RestoredPatch
            | AfterImage::Unverified => false,
        };
        Ok(matches && Proof::read(file)? == proof)
    }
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
