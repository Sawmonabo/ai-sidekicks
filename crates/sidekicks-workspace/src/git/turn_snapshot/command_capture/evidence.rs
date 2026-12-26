//! Worktree facts Git trees cannot represent. Keep the raw size and permissions
//! from the listing. Line endings, filters and encoding conversions can hide
//! changes to the original bytes even when the total size stays the same.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::{
    RegularFileOpen, file_facts_of, file_mode_from_metadata, file_mode_of, open_regular_file,
    path_from_program_output,
};
use sidekicks_std::file::checked_file_digest;

use super::{TreeChange, TreeEntry, read_diff_tree_side, read_tree_changes, split_at_nul};
use crate::git::is_checkout_path;
use crate::git::turn_snapshot::capture::{
    LARGE_FILE_BYTES, SizePartition, TURN_SNAPSHOT_SUBJECT, split_nul_terminated_listing_bytes,
};
use crate::git::turn_snapshot::capture_steps::{
    CaptureStepError, DiffTreeReadError, SnapshotCheckout, joined,
};

// A repository may apply a custom filter to every file. Never hash the entire
// checkout a second time. An unverified original cannot authorize a restore.
const FILTER_READ_BYTES: u64 = 32 * 1024 * 1024;

// Bound both the metadata trailer and guest payload. Only exceptions
// travel, with paths relative to the checkout. Leave room for the tree
// diff and two sets of evidence in the same recovery reply.
const EVIDENCE_BYTES: usize = 2 * 1024 * 1024;

/// Project-file metadata needed to verify a recovered turn's before-images.
pub(in crate::git::turn_snapshot) const EVIDENCE_TRAILER: &str = "Worktree-Files: ";

/// Evidence from the checkout's own disk. Match names by text so a Windows
/// host never treats a guest's literal backslash as a separator.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileEvidence {
    #[serde(skip)]
    observed: HashMap<String, (u64, u32)>,
    prefix: String,
    saved: Saved,
    missing: BTreeSet<String>,
    has_non_files: bool,
}

// Only paths with non-default permissions or subject to conversion need
// individual facts. Keep the trailer deterministic and free of absolute names.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Saved {
    mode: Option<u32>,
    exceptions: BTreeMap<String, (u64, u32)>,
    filtered: BTreeMap<String, String>,
    excluded: BTreeSet<String>,
    unchecked_filters: bool,
    incomplete: bool,
}

impl Saved {
    fn mode_of(&self, key: &str) -> Option<u32> {
        self.exceptions
            .get(key)
            .map(|&(_, mode)| mode)
            .or(self.mode)
    }

    fn large(&self, key: &str) -> bool {
        self.exceptions
            .get(key)
            .is_some_and(|&(size, _)| size > LARGE_FILE_BYTES)
    }

    // The most common mode can change between captures. Compare each file's
    // effective permissions, independent of which listing needed an exception.
    fn changed(&self, after: &Self, key: &str) -> bool {
        self.mode_of(key)
            .zip(after.mode_of(key))
            .is_some_and(|(a, b)| a != b)
            || self
                .filtered
                .get(key)
                .zip(after.filtered.get(key))
                .is_some_and(|(a, b)| a != b)
    }
}

impl FileEvidence {
    /// Keep the permissions and raw size from the listing itself.
    pub(in crate::git::turn_snapshot) fn observe(&mut self, relative: &Path, metadata: &Metadata) {
        if metadata.is_file() {
            if let Some(path) = name(relative) {
                self.observed
                    .insert(path, (metadata.len(), file_mode_from_metadata(metadata)));
            } else {
                self.saved.incomplete = true;
            }
        } else {
            // A gitlink, for example, says nothing about work inside the other checkout.
            self.has_non_files = true;
        }
    }

    /// Whole-checkout comparisons require more than a usable image for one path.
    pub(super) fn is_complete(&self) -> bool {
        !self.prefix.is_empty()
            && !self.has_non_files
            && !self.saved.incomplete
            && !self.saved.unchecked_filters
            && self.saved.excluded.is_empty()
            && self.missing.is_empty()
    }

    /// The original mode only if the captured blob can restore the raw bytes.
    pub fn permissions(&self, path: &str, size: u64, digest: &str) -> Option<u32> {
        let key = path.strip_prefix(&self.prefix)?;
        if self
            .saved
            .filtered
            .get(key)
            .is_some_and(|raw| raw != digest)
        {
            return None;
        }
        if self
            .saved
            .exceptions
            .get(key)
            .is_some_and(|(expected, _)| *expected != size)
        {
            return None;
        }
        self.mode(path)
    }

    /// A large file had no Git blob. Its absence must have been seen directly.
    pub fn missing(&self, path: &str) -> bool {
        !self.saved.incomplete
            && path
                .strip_prefix(&self.prefix)
                .is_some_and(|key| self.missing.contains(key))
    }

    /// A turn snapshot cannot supply a before-image for an oversized file.
    pub fn is_large(&self, path: &str) -> bool {
        path.strip_prefix(&self.prefix)
            .is_some_and(|key| self.saved.large(key))
    }

    /// Permission changes are independent of the executable bit Git records.
    pub fn mode(&self, path: &str) -> Option<u32> {
        if self.excludes(path) {
            return None;
        }
        let key = path.strip_prefix(&self.prefix)?;
        self.saved.mode_of(key)
    }

    /// A file hidden at either observation is never a verified creation or deletion.
    pub fn excludes(&self, path: &str) -> bool {
        let Some(mut key) = path.strip_prefix(&self.prefix) else {
            return true;
        };
        let Some(separator) = self.prefix.chars().next_back() else {
            return true;
        };
        loop {
            if self.saved.incomplete || self.saved.excluded.contains(key) {
                return true;
            }
            let Some((parent, _)) = key.rsplit_once(separator) else {
                return false;
            };
            key = parent;
        }
    }

    /// Detect changes invisible to diff-tree, such as a permission-only
    /// write or CRLF becoming LF in a text file. The changed names in the
    /// tree diff have their own byte and permission checks.
    pub fn has_unrecorded_changes<'a>(
        &'a self,
        after: &'a Self,
        recorded: impl Iterator<Item = &'a str>,
    ) -> bool {
        if self.saved.incomplete || after.saved.incomplete || self.prefix != after.prefix {
            return true;
        }
        let recorded: HashSet<_> = recorded
            .filter_map(|path| path.strip_prefix(&self.prefix))
            .collect();
        let before = &self.saved;
        let after = &after.saved;
        if before.unchecked_filters || after.unchecked_filters {
            return true;
        }
        before
            .exceptions
            .keys()
            .chain(after.exceptions.keys())
            .any(|path| {
                !recorded.contains(path.as_str())
                    && (before.changed(after, path)
                        || before.filtered.get(path) != after.filtered.get(path)
                        || ((before.large(path) || after.large(path))
                            && before.exceptions.get(path) != after.exceptions.get(path)))
            })
    }

    fn protect(&mut self, relative: &Path) {
        if let Some(key) = name(relative) {
            self.saved.excluded.insert(key);
        } else {
            self.saved.incomplete = true;
        }
    }

    fn bound(&mut self) {
        if !serde_json::to_vec(&*self).is_ok_and(|json| json.len() <= EVIDENCE_BYTES) {
            self.saved = Saved {
                incomplete: true,
                ..Saved::default()
            };
            self.missing.clear();
        }
    }

    /// Record only facts that depend on the project, never the checkout location.
    pub(in crate::git::turn_snapshot) fn append_trailer(
        &self,
        message: &mut String,
        subject: &str,
    ) {
        if subject == TURN_SNAPSHOT_SUBJECT {
            message.push('\n');
            message.push_str(EVIDENCE_TRAILER);
            message.push_str(&serde_json::to_string(&self.saved).expect("text names and integers"));
            message.push('\n');
        }
    }

    /// Interpret the saved names at the verified checkout's current location.
    pub(in crate::git::turn_snapshot) fn from_trailer(
        root: &Path,
        text: &str,
    ) -> serde_json::Result<Self> {
        Ok(Self {
            prefix: prefix(root),
            saved: serde_json::from_str(text)?,
            ..Self::default()
        })
    }

    /// Check the omitted names before releasing the checkout. A link, an
    /// unreadable file or an unknown directory never proves deletion.
    pub(super) async fn check_absences(
        &mut self,
        root: &Path,
        omitted: Vec<PathBuf>,
    ) -> io::Result<()> {
        if omitted.is_empty() {
            return Ok(());
        }
        let root = root.to_owned();
        self.missing = joined(
            tokio::task::spawn_blocking(move || {
                let mut missing = BTreeSet::new();
                for path in omitted {
                    if let Some(key) = name(&path)
                        && matches!(open_regular_file(&root, &path), Ok(RegularFileOpen::Gone))
                    {
                        missing.insert(key);
                    }
                }
                Ok(missing)
            })
            .await,
        )?;
        self.bound();
        Ok(())
    }
}

impl SnapshotCheckout<'_> {
    /// Git stores only the executable bit and may normalize file contents. Read
    /// the saved blob for a worktree-only change from the immutable tree, even
    /// when both captures have the same tree ID.
    pub(in crate::git::turn_snapshot) async fn file_changes(
        &self,
        (before_tree, before): (&GitObjectId, &FileEvidence),
        (after_tree, after): (&GitObjectId, &FileEvidence),
    ) -> Result<Vec<TreeChange>, CaptureStepError> {
        let mut changes = if before_tree == after_tree {
            Vec::new()
        } else {
            read_tree_changes(
                self.git,
                self.place,
                self.root,
                self.capture_folder,
                before_tree,
                after_tree,
            )
            .await?
        };
        let old = &before.saved;
        let new = &after.saved;
        if old.incomplete || new.incomplete || before.prefix != after.prefix {
            return Ok(changes);
        }
        let recorded: HashSet<_> = changes.iter().map(TreeChange::path).collect();
        let changed = |key: &str| {
            // When a large worktree file shrinks to its older indexed blob, Git's
            // two entries may match. The closing blob still proves the new bytes.
            !recorded.contains(Path::new(key))
                && !new.large(key)
                && (old.large(key) || old.changed(new, key))
        };
        if !old.mode.zip(new.mode).is_some_and(|(a, b)| a != b)
            && !old
                .exceptions
                .keys()
                .chain(new.exceptions.keys())
                .any(|key| changed(key))
        {
            return Ok(changes);
        }
        // Only regular files present in both trees can have a worktree-only
        // change. Added, removed and type-changed paths already have a record.
        let listing = self
            .tree_output(&["ls-tree", "-r", "-z", before_tree.as_str()])
            .await?;
        let mut extra = Vec::new();
        tree_entries(&listing, before_tree.as_str().len(), |path, entry| {
            let key = name(&path).ok_or(DiffTreeReadError::OutsideCheckout)?;
            let absolute = format!("{}{key}", before.prefix);
            if entry.is_regular_file()
                && changed(&key)
                && !before.excludes(&absolute)
                && !after.excludes(&absolute)
            {
                extra.push(TreeChange::Modified {
                    path,
                    before: entry.clone(),
                    after: entry,
                });
            }
            Ok(())
        })?;
        changes.extend(extra);
        changes.sort_unstable_by(|a, b| a.path().as_os_str().cmp(b.path().as_os_str()));
        Ok(changes)
    }
}

/// Read a complete recursive Git tree listing. A partial record or a name
/// outside the checkout invalidates even conclusions about absent paths.
pub(crate) fn tree_entries(
    mut rest: &[u8],
    width: usize,
    mut visit: impl FnMut(PathBuf, TreeEntry) -> Result<(), DiffTreeReadError>,
) -> Result<(), DiffTreeReadError> {
    while !rest.is_empty() {
        let (record, next) = split_at_nul(rest).ok_or(DiffTreeReadError::UnterminatedHeader)?;
        rest = next;
        let mut parts = record.splitn(2, |&byte| byte == b'\t');
        let header = parts.next().ok_or(DiffTreeReadError::MalformedHeader)?;
        let path = parts.next().ok_or(DiffTreeReadError::MissingPath)?;
        let path = path_from_program_output(path.to_vec()).map_err(DiffTreeReadError::PathText)?;
        if !is_checkout_path(&path) {
            return Err(DiffTreeReadError::OutsideCheckout);
        }
        let mut fields = header.split(|&byte| byte == b' ');
        let mode = fields.next().ok_or(DiffTreeReadError::MalformedHeader)?;
        let kind = fields.next().ok_or(DiffTreeReadError::MalformedHeader)?;
        let object = fields.next().ok_or(DiffTreeReadError::MalformedHeader)?;
        if fields.next().is_some() || object.len() != width {
            return Err(DiffTreeReadError::MalformedHeader);
        }
        let entry = read_diff_tree_side(mode, object)?.ok_or(DiffTreeReadError::HalfSide)?;
        if (entry.is_gitlink() && kind != b"commit") || (!entry.is_gitlink() && kind != b"blob") {
            return Err(DiffTreeReadError::MalformedHeader);
        }
        visit(path, entry)?;
    }
    Ok(())
}

// Follow the same component spelling as the recorded checkout path.
fn prefix(root: &Path) -> String {
    let mut prefix = root.to_string_lossy().into_owned();
    if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
        prefix.push(std::path::MAIN_SEPARATOR);
    }
    prefix
}

fn name(relative: &Path) -> Option<String> {
    if !is_checkout_path(relative) {
        return None;
    }
    let mut path = PathBuf::new();
    path.extend(relative.components());
    path.into_os_string().into_string().ok()
}

impl SizePartition {
    /// Skipped files and embedded repositories are unknown, never absent.
    pub(in crate::git::turn_snapshot) fn protect_omitted<'a>(
        &mut self,
        ignored: impl Iterator<Item = &'a [u8]>,
    ) {
        let embedded = split_nul_terminated_listing_bytes(&self.staged_listing)
            .filter(|entry| entry.ends_with(b"/"));
        let mut protect = |raw: &[u8]| {
            if let Ok(path) = path_from_program_output(raw.to_vec()) {
                self.evidence.protect(&path);
            } else {
                self.evidence.saved.incomplete = true;
            }
        };
        ignored.for_each(&mut protect);
        embedded.for_each(protect);
        self.evidence.bound();
    }

    /// Keep raw digests for every kind of conversion, including line endings.
    /// The command's index and Git environment match its subsequent staging.
    pub(in crate::git::turn_snapshot) async fn verify_filters(
        &mut self,
        checkout: &SnapshotCheckout<'_>,
        index: &Path,
    ) -> Result<(), CaptureStepError> {
        // A plain folder's private info/attributes disables every conversion
        // for every path. Reading those directives would hash the whole folder.
        let attributes = if checkout.capture_folder.is_plain() {
            Vec::new()
        } else {
            let call = checkout.attribute_call(
                index,
                &["check-attr", "--all", "-z", "--stdin"],
                &self.staged_listing,
            );
            checkout.git.run(checkout.place, call).await?.stdout
        };
        let root = checkout.root.to_owned();
        let mut evidence = std::mem::take(&mut self.evidence);
        self.evidence = joined(
            tokio::task::spawn_blocking(move || {
                evidence.read_filtered(&root, &attributes)?;
                Ok(evidence)
            })
            .await,
        )
        .map_err(CaptureStepError::PathSizes)?;
        Ok(())
    }
}

/// Visit conversion attributes from Git's NUL-delimited check-attr --all
/// output without interpreting guest paths on a host.
pub(crate) fn conversions(
    answer: &[u8],
    mut visit: impl FnMut(&[u8], &[u8], &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    attributes(answer, |path, attribute, value| {
        // An attribute value can itself be a driver named "unset" or
        // "unspecified". Only the attribute name rules out conversion.
        if matches!(
            attribute,
            b"filter" | b"working-tree-encoding" | b"ident" | b"text" | b"eol" | b"crlf"
        ) {
            visit(path, attribute, value)?;
        }
        Ok(())
    })
}

/// Visit complete path, attribute and value triples from check-attr --all -z.
/// Fail on a truncated response or a malformed record.
pub(crate) fn attributes(
    answer: &[u8],
    mut visit: impl FnMut(&[u8], &[u8], &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let malformed = || io::Error::other("Git returned an incomplete file attribute");
    let mut fields = answer.split(|&b| b == 0);
    loop {
        let path = fields.next().ok_or_else(malformed)?;
        if path.is_empty() {
            if fields.next().is_some() {
                return Err(malformed());
            }
            break;
        }
        let attribute = fields.next().ok_or_else(malformed)?;
        let value = fields.next().ok_or_else(malformed)?;
        if attribute.is_empty() {
            return Err(malformed());
        }
        visit(path, attribute, value)?;
    }
    Ok(())
}

impl FileEvidence {
    fn read_filtered(&mut self, root: &Path, answer: &[u8]) -> io::Result<()> {
        self.prefix = prefix(root);
        let mut counts = BTreeMap::<u32, usize>::new();
        for &(_, mode) in self.observed.values() {
            *counts.entry(mode).or_default() += 1;
        }
        self.saved.mode = counts
            .into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(mode, _)| mode);
        let mut remaining = FILTER_READ_BYTES;
        conversions(answer, |path, _, _| {
            let relative = path_from_program_output(path.to_vec())?;
            let Some(key) = name(&relative) else {
                return Ok(());
            };
            let Some(&(size, mode)) = self.observed.get(&key) else {
                return Ok(());
            };
            if self
                .saved
                .exceptions
                .insert(key.clone(), (size, mode))
                .is_some()
            {
                return Ok(());
            }
            if size > LARGE_FILE_BYTES || size > remaining {
                self.saved.unchecked_filters = true;
                self.protect(&relative);
                return Ok(());
            }
            remaining -= size;
            match raw_digest(root, &relative, size, mode) {
                Ok(digest) => {
                    self.saved.filtered.insert(key, digest);
                }
                Err(_) => {
                    self.saved.unchecked_filters = true;
                    self.protect(&relative);
                }
            }
            Ok(())
        })?;
        for (key, (size, mode)) in std::mem::take(&mut self.observed) {
            if Some(mode) != self.saved.mode || size > LARGE_FILE_BYTES {
                self.saved.exceptions.insert(key, (size, mode));
            }
        }
        Ok(())
    }
}

fn raw_digest(root: &Path, relative: &Path, size: u64, mode: u32) -> io::Result<String> {
    let changed = || io::Error::other("The filtered file changed during capture");
    let RegularFileOpen::Opened(file) = open_regular_file(root, relative)? else {
        return Err(changed());
    };
    let facts = file_facts_of(&file)?;
    if facts.size != size || file_mode_of(&file)? != mode {
        return Err(changed());
    }
    checked_file_digest(&file, facts, mode)?.ok_or_else(changed)
}
