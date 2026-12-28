//! The reclaim of a deleted run's objects from a capture folder that stays. A prune marks the
//! folder before it deletes the run's refs, one empty file per run in `reclaims/`, and the next
//! sweep pass repacks the folder, with nothing attached, from every capture the store still holds
//! there: every ref the folder holds, the points its caller hands it and each kept index's
//! entries. A pack written or touched within the hour is left as it is, since a capture under way
//! may have found an object in it; the marks go once the folder holds nothing outside that set.

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{FileFacts, HeldFolder, file_facts_of};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::data_folder::removal::StoredTree;
use tokio::time::Instant;

use super::answers::read_object_ids;
use super::leftovers::{pack_id, stale_cutoff};
use super::pack_file::{PackFiles, remaining};
use super::storage::{SelectedFile, SweepStorage, listed_entries, require_exact_name};
use super::{
    CapturePacking, PACK_INDEX_EXTENSION, PACK_REVERSE_INDEX_EXTENSION, PACK_SIZE_LIMIT_PIN,
    PATH_WALK_PIN, PackingError, SweepPoints, pack_name_base,
};
use crate::git::cat_file::object_lines;
use crate::git::process::{GitCall, GitError};
use crate::git::turn_snapshot::capture::CORE_FSYNC_PIN;
use crate::git::turn_snapshot::capture_folder::{in_git_folder, is_sha256_name};
use crate::git::turn_snapshot::capture_steps::joined;
use crate::git::turn_snapshot::refs::{USE_REPLACE_REFS_PIN, build_run_snapshot_ref_prefix};
use crate::git::turn_snapshot::retention::RunContextKey;
use crate::git::turn_snapshot::service::prune::PruneTarget;

/// The folder in a capture folder holding one empty file per run whose refs a prune deletes from
/// it and whose objects a sweep has yet to reclaim, each named for the run's key.
const RECLAIMS_SEGMENT: &str = "reclaims";

/// A set-aside data file retains its index until recovery or retirement.
pub(super) const RECLAIM_PACK_PREFIX: &str = "tmp_reclaim_";

// One open file per due run stays pinned through packing. Leave room for
// Git, the database and other sessions even after a large batch of deletions.
// Only due marks take a slot. A full batch advances the next pass even on refusal.
const HELD_MARK_LIMIT: usize = 32;

// Keep a bounded number of open files even for a folder with thousands of packs.
// Check all three identities again before pinning one family for retirement.
struct FolderPack {
    name: PathBuf,
    data: FileFacts,
    index: FileFacts,
    reverse: Option<FileFacts>,
}

type KeptIndexes = BTreeMap<PathBuf, FileFacts>;

struct ReclaimSelection {
    due: Arc<DueMarks>,
    indexes: Arc<KeptIndexes>,
    replacement: Option<PackFiles>,
    started: Instant,
}

/// The original empty mark, retained with its parent through the ref transaction.
pub struct ReclaimMark {
    folder: Arc<HeldFolder>,
    file: fs::File,
    facts: FileFacts,
}

struct ListedMarks {
    parent: Arc<HeldFolder>,
    runs: Vec<RunContextKey>,
}

/// Only these open marks may be retired by this pass.
pub(super) struct DueMarks {
    storage: Arc<SweepStorage>,
    marks: Vec<(RunContextKey, ReclaimMark)>,
}

impl ReclaimMark {
    fn create(capture: &StoredTree, run: RunContextKey) -> io::Result<Self> {
        let path = capture.path().join(RECLAIMS_SEGMENT);
        let folder = match HeldFolder::open_stored(capture.path(), &path).none_if_missing()? {
            Some(folder) => folder,
            None => capture
                .held()?
                .create_held_private_child(capture.path(), RECLAIMS_SEGMENT.as_ref())?,
        };
        verify_parent(capture, &folder)?;
        let name = PathBuf::from(run.to_string());
        let file = match folder.open_isolated_file(&path, &name)? {
            Some((file, _)) => file,
            None => folder
                .create_empty_child(&path, &name)
                .map_err(io::Error::other)?,
        };
        let mark = Self {
            folder: Arc::new(folder),
            facts: file_facts_of(&file)?,
            file,
        };
        mark.verify(capture, run)?;
        Ok(mark)
    }

    // A single inaccessible child must not strand other runs or failed packs.
    fn open(
        target: &PruneTarget,
        folder: Arc<HeldFolder>,
        run: RunContextKey,
    ) -> io::Result<Option<Self>> {
        let path = target.capture.path().join(RECLAIMS_SEGMENT);
        let name = run.to_string();
        let error = match folder.open_isolated_file(&path, Path::new(&name)) {
            Ok(Some((file, facts))) if facts.size == 0 => {
                return Ok(Some(Self {
                    folder,
                    file,
                    facts,
                }));
            }
            Ok(Some(_)) => io::Error::other("the reclaim mark is not empty"),
            Ok(None) => return Ok(None),
            Err(error) => error,
        };
        report_blocked(target, &folder, run, &error)?;
        Ok(None)
    }

    pub(in crate::git::turn_snapshot) fn verify(
        &self,
        capture: &StoredTree,
        run: RunContextKey,
    ) -> io::Result<()> {
        verify_parent(capture, &self.folder)?;
        let path = capture.path().join(RECLAIMS_SEGMENT);
        let name = PathBuf::from(run.to_string());
        let (_, facts) = self
            .folder
            .open_isolated_file(&path, &name)?
            .ok_or(io::ErrorKind::NotFound)?;
        if facts != self.facts || facts.size != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        require_exact_name(&self.folder, &path, name.as_os_str())?;
        capture.verify()
    }

    fn remove(&self, target: &PruneTarget, run: RunContextKey) -> io::Result<()> {
        let capture = &target.capture;
        let path = capture.path().join(RECLAIMS_SEGMENT);
        let name = PathBuf::from(run.to_string());
        self.verify(capture, run)?;
        if self
            .folder
            .remove_regular_file_while(&path, &name, &self.file, || {
                target.verify()?;
                verify_parent(capture, &self.folder)?;
                require_exact_name(&self.folder, &path, name.as_os_str())?;
                Ok(file_facts_of(&self.file)? == self.facts)
            })?
        {
            Ok(())
        } else {
            Err(io::Error::other("the selected reclaim mark changed"))
        }
    }
}

impl DueMarks {
    /// Continue after the last full batch so an undeletable prefix cannot
    /// monopolize the available handles.
    pub(super) fn resume_after(&self) -> Option<RunContextKey> {
        self.marks
            .last()
            .filter(|_| self.marks.len() == HELD_MARK_LIMIT)
            .map(|(run, _)| *run)
    }

    // One verified mark suffices to reclaim the folder. Each removal must
    // still pass its own final check, even if another mark was verified here.
    fn still_due(&self) -> io::Result<bool> {
        self.storage.verify()?;
        for (run, mark) in &self.marks {
            match mark.verify(&self.storage.target.capture, *run) {
                Ok(()) => return Ok(true),
                Err(error) => report_blocked(&self.storage.target, &mark.folder, *run, &error)?,
            }
        }
        Ok(false)
    }

    fn require_selection(&self, indexes: &KeptIndexes) -> io::Result<()> {
        if !self.still_due()? {
            return Err(io::Error::other("the capture reclaim selection changed"));
        }
        self.require_indexes(indexes)
    }

    fn require_indexes(&self, indexes: &KeptIndexes) -> io::Result<()> {
        if list_kept_indexes(&self.storage.indexes)? != *indexes {
            return Err(io::Error::other("the kept capture indexes changed"));
        }
        Ok(())
    }

    fn remove(&self, indexes: &KeptIndexes) -> io::Result<()> {
        self.require_indexes(indexes)?;
        for (run, mark) in &self.marks {
            self.storage.verify()?;
            if let Err(error) = mark.remove(&self.storage.target, *run) {
                report_blocked(&self.storage.target, &mark.folder, *run, &error)?;
            }
        }
        Ok(())
    }
}

impl CapturePacking {
    /// Mark exactly the capture selected for the ref transaction. Never
    /// recreate a missing capture or truncate a preexisting file. Fail on
    /// a displaced selection or an invalid mark.
    pub async fn mark_reclaim_due(
        &self,
        capture: &StoredTree,
        run_key: RunContextKey,
    ) -> io::Result<ReclaimMark> {
        let capture = capture.clone();
        joined(
            self.folder_work
                .run_blocking(move || ReclaimMark::create(&capture, run_key))
                .await,
        )
    }

    /// Hold each due mark from the ref check until removal. A mark with refs
    /// waits for the prune. Unrecognized entries never authorize a reclaim.
    pub(super) async fn read_due_marks(
        &self,
        place: Option<&Place>,
        storage: Arc<SweepStorage>,
        after: Option<RunContextKey>,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<Option<DueMarks>, PackingError> {
        let folder = hold.key();
        let capture = storage.target.capture.clone();
        let listing = joined(run_blocking(move || list_marks(&capture, after)).await)
            .map_err(PackingError::Folder)?;
        let Some(ListedMarks { parent, runs }) = listing else {
            return Ok(None);
        };
        let mut marks = Vec::new();
        for run in runs {
            let parent = Arc::clone(&parent);
            let selected = Arc::clone(&storage.target);
            let mark =
                joined(run_blocking(move || ReclaimMark::open(&selected, parent, run)).await)
                    .map_err(PackingError::Folder)?;
            let Some(mark) = mark else {
                continue;
            };
            let prefix = build_run_snapshot_ref_prefix(run);
            let arguments = in_git_folder(
                folder,
                &[],
                &[
                    "for-each-ref",
                    "--count=1",
                    "--format=%(refname)",
                    prefix.as_str(),
                ],
            );
            let call = GitCall::read(arguments).with_environment("GIT_COMMON_DIR", folder);
            if self.git.run(place, call).await?.stdout.is_empty() {
                marks.push((run, mark));
                if marks.len() == HELD_MARK_LIMIT {
                    break;
                }
            }
        }
        Ok((!marks.is_empty()).then_some(DueMarks { storage, marks }))
    }

    /// Repacks the held capture folder, with nothing attached, from what its refs, the objects
    /// `kept` names and its kept indexes reach, dropping every pack older than an hour that
    /// held anything else, then removes `due_marks` once the folder holds nothing outside that
    /// set. Every git call shares one fold's time bound. Failed removals stay due.
    pub(super) async fn reclaim(
        &self,
        place: Option<&Place>,
        kept: &SweepPoints,
        due_marks: DueMarks,
        hold: &KeyHold<'_, PathBuf>,
    ) -> Result<(), PackingError> {
        let folder = hold.key();
        let due_marks = Arc::new(due_marks);
        let selected = Arc::clone(&due_marks);
        if !joined(run_blocking(move || selected.still_due()).await)
            .map_err(PackingError::Folder)?
        {
            return Ok(());
        }
        let started = Instant::now();
        let storage = &due_marks.storage;
        let (kept, indexes) = self
            .read_kept_objects(place, storage, started, kept)
            .await?;
        let indexes = Arc::new(indexes);
        let selected = Arc::clone(storage);
        let older = joined(run_blocking(move || list_old_packs(&selected)).await)
            .map_err(PackingError::Folder)?;
        let mut is_dropping = false;
        for pack in &older {
            let name = pack.name.with_extension(PACK_INDEX_EXTENSION);
            if self
                .read_pack_index(place, storage, name, pack.index, started)
                .await?
                .iter()
                .any(|object| !kept.contains(object))
            {
                is_dropping = true;
                break;
            }
        }
        let mut published = None;
        if is_dropping {
            let mut arguments = in_git_folder(
                folder,
                &[
                    &CORE_FSYNC_PIN,
                    &PACK_SIZE_LIMIT_PIN,
                    &PATH_WALK_PIN,
                    &USE_REPLACE_REFS_PIN,
                ],
                &["pack-objects", "-q", "--non-empty"],
            );
            arguments.push(pack_name_base(folder));
            let input = storage.pack_input(kept.iter().cloned().collect()).await?;
            let before = Arc::clone(&due_marks);
            let selected = Arc::clone(&indexes);
            joined(run_blocking(move || before.require_selection(&selected)).await)
                .map_err(PackingError::Folder)?;
            let call = GitCall::read(arguments).with_input(input);
            let output = self.git.run_within(place, call, remaining(started)).await?;
            let replacement = self
                .replacement_pack(place, storage, &output.stdout, &kept, started)
                .await?;
            let selection = Arc::new(ReclaimSelection {
                due: Arc::clone(&due_marks),
                indexes: Arc::clone(&indexes),
                replacement,
                started,
            });
            storage.before_prune().await?;
            let retiring = Arc::clone(&selection);
            joined(
                self.folder_work
                    .run_blocking(move || {
                        for pack in &older {
                            retiring.remove_pack(pack)?;
                        }
                        retiring.verify()
                    })
                    .await,
            )
            .map_err(PackingError::Folder)?;
            self.prune_packed(place, storage).await?;
            published = Some(selection);
        }
        let arguments = in_git_folder(
            folder,
            &[],
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname)",
                "--unordered",
            ],
        );
        let output = self
            .git
            .run_within(place, GitCall::read(arguments), remaining(started))
            .await?;
        // A fresh pack, or a capture under way, may still hold what the deleted run alone reached;
        // the marks stay for the next pass then.
        let present: HashSet<_> = read_object_ids(&output.stdout, "cat-file")?
            .into_iter()
            .collect();
        if !kept.is_subset(&present) {
            return Err(PackingError::Folder(io::Error::other(
                "the capture store lost a retained object",
            )));
        }
        if present == kept {
            joined(
                self.folder_work
                    .run_blocking(move || {
                        if let Some(selection) = &published {
                            selection.verify()?;
                        }
                        due_marks.remove(&indexes)
                    })
                    .await,
            )
            .map_err(PackingError::Folder)?;
        }
        Ok(())
    }

    // Keep what refs, command commits, wave trees and indexes reach locally. Skip any
    // objects the captures borrow from the repository.
    async fn read_kept_objects(
        &self,
        place: Option<&Place>,
        storage: &SweepStorage,
        started: Instant,
        kept: &SweepPoints,
    ) -> Result<(HashSet<GitObjectId>, KeptIndexes), PackingError> {
        const LISTING: [&str; 5] = [
            "rev-list",
            "--objects",
            "--no-object-names",
            "--no-walk",
            "--missing=allow-any",
        ];
        let folder = storage.target.capture.path();
        let mut arguments = LISTING.to_vec();
        arguments.extend(["--all", "--stdin"]);
        // Older Git accepts missing descendants but rejects a missing starting object.
        // A command can belong to another folder and a wave can borrow its whole tree.
        let mut roots: Vec<_> = kept
            .points
            .iter()
            .map(|point| &point.commit)
            .chain(&kept.kept_commits)
            .chain(&kept.wave_trees)
            .collect();
        roots.sort_unstable();
        roots.dedup();
        let timeout = remaining(started);
        let types = tokio::time::timeout(timeout, self.object_types(place, folder, None, &roots))
            .await
            .map_err(|_elapsed| GitError::TimedOut { timeout })??;
        let local = object_lines(
            roots
                .into_iter()
                .zip(types)
                .filter_map(|(root, kind)| kind.map(|_| root)),
        );
        let call = GitCall::read(in_git_folder(folder, &[&USE_REPLACE_REFS_PIN], &arguments))
            .with_input(local);
        let output = self.git.run_within(place, call, remaining(started)).await?;
        let mut kept: HashSet<GitObjectId> = read_object_ids(&output.stdout, "rev-list")?
            .into_iter()
            .collect();
        let indexes = storage.indexes.clone();
        let kept_indexes = joined(run_blocking(move || list_kept_indexes(&indexes)).await)
            .map_err(PackingError::Folder)?;
        // A command capture under way reuses its kept index's entries without writing them again.
        let mut arguments = LISTING.to_vec();
        arguments.extend(["--indexed-objects", "--stdin"]);
        for (name, &facts) in &kept_indexes {
            let indexes = storage.indexes.clone();
            let name = name.clone();
            let index =
                joined(run_blocking(move || SelectedFile::require(&indexes, &name, facts)).await)
                    .map_err(PackingError::Folder)?;
            let call = GitCall::read(in_git_folder(folder, &[&USE_REPLACE_REFS_PIN], &arguments))
                .with_environment("GIT_INDEX_FILE", storage.indexes.path().join(&index.name))
                .with_input(Vec::new());
            let output = self.git.run_within(place, call, remaining(started)).await?;
            let indexes = storage.indexes.clone();
            joined(run_blocking(move || index.verify(&indexes)).await)
                .map_err(PackingError::Folder)?;
            kept.extend(read_object_ids(&output.stdout, "rev-list")?);
        }
        Ok((kept, kept_indexes))
    }
}

// Only child failures are recoverable here. A displaced capture, changed
// parent or failed directory read still fails the pass.
fn report_blocked(
    target: &PruneTarget,
    folder: &HeldFolder,
    run: RunContextKey,
    error: &io::Error,
) -> io::Result<()> {
    target.verify()?;
    verify_parent(&target.capture, folder)?;
    tracing::warn!(
        %run,
        error = error as &(dyn Error + 'static),
        "a reclaim mark could not be used or removed and will be checked again"
    );
    Ok(())
}

fn verify_parent(capture: &StoredTree, folder: &HeldFolder) -> io::Result<()> {
    let parent = capture.held()?;
    let path = capture.path().join(RECLAIMS_SEGMENT);
    HeldFolder::open_stored(capture.path(), &path)?;
    require_exact_name(parent, capture.path(), OsStr::new(RECLAIMS_SEGMENT))?;
    folder.require_named_entry(&path)
}

// List only canonical spellings produced by RunContextKey. Keep the
// reclaims directory open separately from the consuming iterator.
fn list_marks(
    capture: &StoredTree,
    after: Option<RunContextKey>,
) -> io::Result<Option<ListedMarks>> {
    capture.verify()?;
    let folder = capture.path();
    let path = folder.join(RECLAIMS_SEGMENT);
    let Some(held) = HeldFolder::open_stored(folder, &path).none_if_missing()? else {
        return Ok(None);
    };
    verify_parent(capture, &held)?;
    let mut runs = Vec::new();
    for name in listed_entries(&held, &path)? {
        let name = name?;
        if let Some(run) = name.to_str().and_then(RunContextKey::from_mark_name) {
            runs.push(run);
        }
    }
    held.require_named_entry(&path)?;
    if runs.is_empty() {
        return Ok(None);
    }
    runs.sort_unstable();
    if let Some(last) = after {
        // A retired key need no longer be present. Wrap at the end of the listing.
        let start = runs.partition_point(|run| *run <= last);
        runs.rotate_left(start);
    }
    Ok(Some(ListedMarks {
        parent: Arc::new(held),
        runs,
    }))
}

// Only the real-path digests that command captures write can be kept indexes.
fn list_kept_indexes(folder: &StoredTree) -> io::Result<KeptIndexes> {
    let mut indexes = KeptIndexes::new();
    if folder.is_present() {
        for name in listed_entries(folder.held()?, folder.path())? {
            let name = name?;
            let Some(text) = name.to_str() else {
                continue;
            };
            if is_sha256_name(text) {
                let index =
                    SelectedFile::open(folder, Path::new(&name))?.ok_or(io::ErrorKind::NotFound)?;
                indexes.insert(index.name, index.facts);
            } else if is_sha256_name(&text.to_ascii_lowercase()) {
                // A checkout on a case-insensitive disk can still open this spelling.
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
    }
    folder.verify()?;
    Ok(indexes)
}

fn list_old_packs(storage: &SweepStorage) -> io::Result<Vec<FolderPack>> {
    storage.verify()?;
    let folder = &storage.packs;
    let mut older = Vec::new();
    let cutoff = stale_cutoff();
    let names =
        listed_entries(folder.held()?, folder.path())?.collect::<io::Result<HashSet<_>>>()?;
    for name in &names {
        let path = Path::new(name);
        if pack_id(path).is_none() {
            continue;
        }
        let index = path.with_extension(PACK_INDEX_EXTENSION);
        let reverse = path.with_extension(PACK_REVERSE_INDEX_EXTENSION);
        // Git may have published only the data file. A later publication
        // may also have occupied a name still owed to interrupted recovery.
        if !names.contains(index.as_os_str()) || names.contains(&temporary_name(path)) {
            continue;
        }
        let data = SelectedFile::open(folder, path)?.ok_or(io::ErrorKind::NotFound)?;
        if data.file.metadata()?.modified()? > cutoff {
            continue;
        }
        let reverse_file = SelectedFile::open(folder, &reverse)?;
        if names.contains(reverse.as_os_str()) != reverse_file.is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let index = SelectedFile::open(folder, &index)?.ok_or(io::ErrorKind::NotFound)?;
        older.push(FolderPack {
            name: data.name,
            data: data.facts,
            index: index.facts,
            reverse: reverse_file.map(|file| file.facts),
        });
    }
    storage.verify()?;
    Ok(older)
}

/// Name under the same parent while checking for concurrent touches.
pub(super) fn temporary_name(pack: &Path) -> OsString {
    let mut name = OsString::from(RECLAIM_PACK_PREFIX);
    name.push(pack);
    name
}

impl ReclaimSelection {
    fn verify(&self) -> io::Result<()> {
        if remaining(self.started).is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.due.require_selection(&self.indexes)?;
        if let Some(pair) = &self.replacement {
            pair.verify(&self.due.storage)?;
        }
        Ok(())
    }

    // Pin one family at a time. A capture may touch a pack after the listing.
    // After the exclusive rename, such a touch fails and Git writes a loose copy.
    fn remove_pack(&self, pack: &FolderPack) -> io::Result<()> {
        if self
            .replacement
            .as_ref()
            .is_some_and(|pair| pair.data.name == pack.name)
        {
            return Ok(());
        }
        let folder = &self.due.storage.packs;
        let mut data = SelectedFile::open(folder, &pack.name)?.ok_or(io::ErrorKind::NotFound)?;
        if data.facts.identity == pack.data.identity && data.facts.modified != pack.data.modified {
            return Ok(());
        }
        if data.facts != pack.data {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let index_name = pack.name.with_extension(PACK_INDEX_EXTENSION);
        let index = SelectedFile::require(folder, &index_name, pack.index)?;
        let reverse_name = pack.name.with_extension(PACK_REVERSE_INDEX_EXTENSION);
        let reverse = SelectedFile::open(folder, &reverse_name)?;
        if reverse.as_ref().map(|file| file.facts) != pack.reverse {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let temporary = temporary_name(&pack.name);
        data.rename(folder, Path::new(&temporary), || {
            self.verify()?;
            index.verify(folder)?;
            if let Some(reverse) = &reverse {
                reverse.verify(folder)?;
            }
            Ok(())
        })?;
        let restore = || {
            self.due.storage.verify()?;
            SelectedFile::require(folder, &index_name, pack.index).map(drop)
        };
        if data.facts.modified != pack.data.modified || data.facts.size != pack.data.size {
            return data.rename(folder, &pack.name, restore);
        }

        // Keep the matching index for as long as the data can need recovery.
        // Once the data goes, only orphan sidecars remain for a later pass.
        let check = || -> io::Result<()> {
            self.verify()?;
            if SelectedFile::open(folder, &pack.name)?.is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok(())
        };
        if let Err(error) = data.remove(folder, || {
            check()?;
            index.verify(folder)
        }) {
            if let Err(restore) = data.rename(folder, &pack.name, restore) {
                tracing::warn!(
                    error = &restore as &(dyn Error + 'static),
                    "an interrupted pack retirement needs recovery"
                );
            }
            return Err(error);
        }
        drop(data);
        let orphaned = || {
            check()?;
            if SelectedFile::open(folder, Path::new(&temporary))?.is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok(())
        };
        if let Some(reverse) = reverse {
            reverse.remove(folder, || {
                orphaned()?;
                index.verify(folder)
            })?;
        }
        index.remove(folder, orphaned)
    }
}
