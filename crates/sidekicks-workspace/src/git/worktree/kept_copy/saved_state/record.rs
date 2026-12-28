//! Git's worktree stubs and the branch saved by a rebase. Select the
//! destination immediately after copying the record, before restoring any
//! external refs. Keep its parent and original file through publication.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::{Digest as _, Sha256};
use sidekicks_platforms::{
    ConditionalWrite, EntryIdentity, FileFacts, HeldFolder, entry_identity, file_facts_of,
    open_file_identity, retain_file_attributes, write_file_atomically_while,
};
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::file::clone_or_copy::CopyRoot;
use sidekicks_std::file::tree_copy::TreeCopyFollower;
use sidekicks_std::mutex_lock::{get_mut, lock};

use super::{HEAD_FILE_NAME, REF_STORE_HEAD_STUB};
use crate::git::operations::REBASE_FOLDER_NAMES;
use crate::git::worktree::kept_copy::identity::ChildFolderIdentity;
use crate::git::worktree::kept_copy::original::{EntryStamp, changed, compare_entry};
use crate::git::worktree::tree_records::links::read_link;

// Keep names out of the durable claim. Git has exactly these files that
// this operation can publish directly, at most one of the two rebase files.
const TARGETS: [(&str, &str); 4] = [
    ("", HEAD_FILE_NAME),
    ("refs", "heads"),
    (REBASE_FOLDER_NAMES[0], "head-name"),
    (REBASE_FOLDER_NAMES[1], "head-name"),
];

fn slot(relative: &Path) -> Option<usize> {
    let folder = relative.parent()?;
    let name = relative.file_name()?;
    TARGETS
        .iter()
        .position(|(path, leaf)| folder == Path::new(path) && name == *leaf)
}

/// Retain the actual copy stages until the corresponding destination opens.
/// Unrelated record files cost no additional handles.
pub(in crate::git::worktree) struct Copies<'a> {
    record: &'a Path,
    stages: Mutex<Stages>,
    claim: &'a (dyn Fn(Claim) -> io::Result<()> + Sync),
}

/// At most the four selected original files, held until replacement or seal.
#[derive(Default)]
pub(in crate::git::worktree) struct Stages {
    current: Option<(usize, File)>,
    copied: [Option<io::Result<(File, FileFacts)>>; TARGETS.len()],
}

impl<'a> Copies<'a> {
    /// Observe regular files placed beneath the selected record.
    pub(in crate::git::worktree) fn new(
        record: &'a Path,
        claim: &'a (dyn Fn(Claim) -> io::Result<()> + Sync),
    ) -> Self {
        Self {
            record,
            claim,
            stages: Mutex::default(),
        }
    }

    /// Surface a failed metadata read after an authorized publication.
    pub(in crate::git::worktree) fn check(&self) -> io::Result<()> {
        for entry in &mut lock(&self.stages).copied {
            if matches!(entry, Some(Err(_)))
                && let Some(Err(failure)) = entry.take()
            {
                return Err(failure);
            }
        }
        Ok(())
    }

    /// Keep the handles for all inputs that no direct writer took.
    pub(in crate::git::worktree) fn finish(mut self) -> Stages {
        std::mem::take(get_mut(&mut self.stages))
    }

    fn require(&self, relative: &Path, selected: Option<FileFacts>) -> io::Result<usize> {
        let slot = slot(relative).ok_or_else(changed)?;
        let copied = lock(&self.stages).copied[slot].take().transpose()?;
        if selected != copied.map(|(_, facts)| facts) {
            return Err(changed());
        }
        Ok(slot)
    }
}

impl TreeCopyFollower for Copies<'_> {
    fn file_began(&self, destination: &Path, stage: &File) -> io::Result<()> {
        let relative = destination
            .strip_prefix(self.record)
            .map_err(io::Error::other)?;
        if let Some(index) = slot(relative) {
            let held = retain_file_attributes(stage)?;
            (self.claim)(Claim::Copy(index, open_file_identity(stage)?))?;
            lock(&self.stages).current = Some((index, held));
        }
        Ok(())
    }

    fn file_copied(&self, _: u64) {
        let mut stages = lock(&self.stages);
        if let Some((index, file)) = stages.current.take() {
            stages.copied[index] = Some(file_facts_of(&file).map(|facts| (file, facts)));
        }
    }
}

/// A creation or publication to remember in the existing placement claim.
pub(in crate::git::worktree) enum Claim {
    /// The separate worktree store.
    Refs(ChildFolderIdentity),
    /// A missing parent for the heads stub.
    Directory(EntryIdentity),
    /// The original record entry, before the copy can occupy its name.
    Copy(usize, EntryIdentity),
    /// The selected write, before its atomic rename.
    Write {
        index: usize,
        prior: Option<EntryIdentity>,
        digest: [u8; 32],
    },
}

fn digest(parent: &HeldFolder, identity: EntryIdentity, bytes: &[u8]) -> io::Result<[u8; 32]> {
    let mut proof = Sha256::new();
    proof.update(serde_json::to_vec(&(parent.identity()?, identity)).map_err(io::Error::other)?);
    proof.update(bytes);
    Ok(proof.finalize().into())
}

/// Git's loose HEAD immediately after its symbolic-ref write. Keep it
/// open through Git's own read-back and the final record walk.
pub(in crate::git::worktree) struct LooseHead {
    file: File,
    facts: FileFacts,
    digest: [u8; 32],
}

impl LooseHead {
    /// Select the local files backend's exact symbolic ref. A different
    /// entry or target cannot supersede the original copy.
    pub(in crate::git::worktree) fn read(record: &Path, branch_ref: &str) -> io::Result<Self> {
        let parent = HeldFolder::open_stored(record, record)?;
        let (file, facts) = parent
            .open_isolated_file(record, Path::new(HEAD_FILE_NAME))?
            .ok_or_else(changed)?;
        let (found, bytes) = read_link(record, HEAD_FILE_NAME)?;
        if found != facts || bytes != format!("ref: {branch_ref}\n").as_bytes() {
            return Err(changed());
        }
        let digest = digest(&parent, facts.identity, &bytes)?;
        parent.require_named_entry(record)?;
        Ok(Self {
            file,
            facts,
            digest,
        })
    }
}

/// Only needed until the complete record's digest has been sealed.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::git::worktree) struct Writes {
    directory: Option<EntryIdentity>,
    copies: [Option<EntryIdentity>; TARGETS.len()],
    files: [Option<[u8; 32]>; TARGETS.len()],
}

impl Writes {
    /// Add one proof to a fresh claim, refusing any second publication.
    pub(in crate::git::worktree) fn remember(&mut self, claim: &Claim) -> io::Result<()> {
        match *claim {
            Claim::Directory(id) if self.directory.is_none() => self.directory = Some(id),
            Claim::Copy(index, id) if self.copies[index].is_none() => self.copies[index] = Some(id),
            Claim::Write {
                index,
                prior,
                digest,
            } if self.files[index].is_none() && self.copies[index] == prior => {
                self.files[index] = Some(digest);
            }
            Claim::Refs(_) | Claim::Directory(_) | Claim::Copy(..) | Claim::Write { .. } => {
                return Err(changed());
            }
        }
        Ok(())
    }

    /// During rollback the file may still be the original copied file,
    /// which must also pass the comparison with the saved record.
    pub(in crate::git::worktree) fn published(
        &self,
        record: &Path,
        relative: &Path,
        stamp: EntryStamp,
    ) -> io::Result<bool> {
        if relative == Path::new("refs")
            && let Some(expected) = self.directory
        {
            if stamp.identity != expected || EntryStamp::folder(&record.join(relative))? != stamp {
                return Err(changed());
            }
            return Ok(true);
        }
        let Some(index) = slot(relative) else {
            return Ok(false);
        };
        if Some(stamp.identity) == self.copies[index] {
            return Ok(false);
        }
        let Some(issued) = self.files[index] else {
            // A record may carry a directory such as refs/heads. It
            // has no regular-file stage and still needs the saved comparison.
            if self.copies[index].is_none()
                && !entry_identity(&record.join(relative))?.metadata.is_file()
            {
                return Ok(false);
            }
            return Err(changed());
        };
        let (directory, name) = TARGETS[index];
        let folder = record.join(directory);
        let parent = HeldFolder::open_stored(record, &folder)?;
        let (facts, contents) = read_link(&folder, name)?;
        if facts.identity != stamp.identity
            || digest(&parent, facts.identity, &contents)? != issued
            || EntryStamp::regular(&folder.join(name))? != stamp
        {
            return Err(changed());
        }
        parent.require_named_entry(&folder)?;
        Ok(true)
    }

    /// A completed write must still name the exact published file. Refuse
    /// missing names, an old file restored before seal or a replaced parent.
    pub(in crate::git::worktree) fn verify(
        mut self,
        record: &Path,
        saved: &Path,
        originals: &Stages,
        head: Option<&LooseHead>,
        lookup: impl Fn(&Path) -> Option<EntryStamp>,
    ) -> io::Result<()> {
        if let Some(head) = head {
            let index = slot(Path::new(HEAD_FILE_NAME)).ok_or_else(changed)?;
            if self.files[index].is_some() || file_facts_of(&head.file)? != head.facts {
                return Err(changed());
            }
            self.files[index] = Some(head.digest);
        }
        for (index, (directory, name)) in TARGETS.iter().enumerate() {
            let relative = Path::new(directory).join(name);
            let Some(stamp) = lookup(&relative) else {
                if self.files[index].is_some() || self.copies[index].is_some() {
                    return Err(changed());
                }
                continue;
            };
            if self.files[index].is_some() {
                if !self.published(record, &relative, stamp)? {
                    return Err(changed());
                }
            } else if let Some(copied) = self.copies[index] {
                let (file, facts) = originals.copied[index]
                    .as_ref()
                    .and_then(|entry| entry.as_ref().ok())
                    .ok_or_else(changed)?;
                if copied != stamp.identity
                    || copied != facts.identity
                    || file_facts_of(file)? != *facts
                {
                    return Err(changed());
                }
                compare_entry(record, saved, &relative)?;
                if EntryStamp::regular(&record.join(relative))? != stamp {
                    return Err(changed());
                }
            } else if entry_identity(&record.join(relative))?.metadata.is_file() {
                return Err(changed());
            }
        }
        Ok(())
    }
}

/// A name in the reserved record, including an originally vacant stub.
pub(in crate::git::worktree) struct RecordFile {
    root: Arc<CopyRoot>,
    parent: HeldFolder,
    path: PathBuf,
    name: &'static str,
    original: Option<(File, FileFacts)>,
    slot: usize,
}

/// A payload store needs both stubs in Git's per-worktree directory.
pub(in crate::git::worktree) struct Stubs {
    head: RecordFile,
    heads: RecordFile,
}

impl Stubs {
    /// Keep both targets, refusing a redirect or a departure from the saved record.
    pub(in crate::git::worktree) fn select(
        saved: &Path,
        record: &Path,
        root: &Arc<CopyRoot>,
        copies: &Copies<'_>,
        mut claim: impl FnMut(Claim) -> io::Result<()>,
    ) -> io::Result<Self> {
        let head = RecordFile::select(
            root,
            saved,
            record,
            Path::new(""),
            HEAD_FILE_NAME,
            root.folder(record)?,
            copies,
        )?;
        let refs = Path::new("refs");
        let saved_parent = CopyRoot::open(saved)?.folder_if_present(&saved.join(refs))?;
        let parent = match (root.folder_if_present(&record.join(refs))?, saved_parent) {
            (Some(folder), Some(_)) => folder,
            (None, None) => {
                let made = head.parent.create_held_child(record, refs.as_os_str())?;
                if let Err(failure) = made.identity().and_then(|id| claim(Claim::Directory(id))) {
                    return Err(CleanupFailures::new(
                        failure,
                        made.remove_empty(&record.join(refs))
                            .err()
                            .into_iter()
                            .collect(),
                        "recording the stub folder",
                    )
                    .into_io_error());
                }
                made
            }
            _ => return Err(changed()),
        };
        let heads = RecordFile::select(root, saved, record, refs, "heads", parent, copies)?;
        Ok(Self { head, heads })
    }

    /// Replace the two selected stubs, failing on any change or write error.
    pub(super) fn publish(
        self,
        heads: &[u8],
        mut claim: impl FnMut(Claim) -> io::Result<()>,
    ) -> io::Result<()> {
        self.head.publish(REF_STORE_HEAD_STUB, &mut claim)?;
        self.heads.publish(heads, claim)
    }
}

impl RecordFile {
    fn select(
        root: &Arc<CopyRoot>,
        saved: &Path,
        record: &Path,
        directory: &Path,
        name: &'static str,
        parent: HeldFolder,
        copies: &Copies<'_>,
    ) -> io::Result<Self> {
        let relative = directory.join(name);
        let path = record.join(&relative);
        let path = path.parent().ok_or_else(changed)?.to_owned();
        let original = parent.open_isolated_file(&path, Path::new(name))?;
        let slot = copies.require(&relative, original.as_ref().map(|(_, facts)| *facts))?;
        let source = CopyRoot::open(saved)?;
        let saved_name = saved.join(&relative);
        let saved_parent = saved_name.parent().ok_or_else(changed)?;
        let prior = source
            .folder_if_present(saved_parent)?
            .map(|folder| folder.open_isolated_file(saved_parent, Path::new(name)))
            .transpose()?
            .flatten();
        match (&original, prior) {
            (None, None) => (),
            (Some(_), Some(_)) => {
                compare_entry(record, saved, &relative)?;
            }
            _ => return Err(changed()),
        }
        Ok(Self {
            root: Arc::clone(root),
            parent,
            path,
            name,
            original,
            slot,
        })
    }

    /// Require the same rebase on both sides, including whether one is in progress.
    pub(in crate::git::worktree) fn rebase(
        saved: &Path,
        record: &Path,
        root: &Arc<CopyRoot>,
        copies: &Copies<'_>,
    ) -> io::Result<Option<Self>> {
        let Some(selected) = rebase_folder(saved)? else {
            if rebase_folder(record)?.is_some() {
                return Err(changed());
            }
            return Ok(None);
        };
        let file = Self::select(
            root,
            saved,
            record,
            Path::new(selected),
            "head-name",
            root.folder(&record.join(selected))?,
            copies,
        )?;
        if file.original.is_none() || rebase_folder(record)? != Some(selected) {
            return Err(changed());
        }
        Ok(Some(file))
    }

    /// Only publish while the retained file and directory still match.
    /// Keep the original file's permissions. Fail on any lost selection.
    pub(in crate::git::worktree) fn publish(
        self,
        contents: &[u8],
        claim: impl FnOnce(Claim) -> io::Result<()>,
    ) -> io::Result<()> {
        let original = self.original.as_ref();
        let publication = original.map_or(ConditionalWrite::Create(0o666), |(file, _)| {
            ConditionalWrite::Replace(file)
        });
        let check = || {
            self.root.folder(&self.path)?;
            self.parent.require_named_entry(&self.path)
        };
        let target = self.path.join(self.name);
        let mut permission = Ok(());
        let identity = write_file_atomically_while(
            &target,
            contents,
            &self.parent,
            publication,
            || {
                check()?;
                if let Some((file, facts)) = original {
                    return Ok(file_facts_of(file)? == *facts);
                }
                Ok(true)
            },
            |identity| {
                permission = (|| {
                    let prior = original.map(|(_, facts)| facts.identity);
                    claim(Claim::Write {
                        index: self.slot,
                        prior,
                        digest: digest(&self.parent, identity, contents)?,
                    })?;
                    check()?;
                    let named = self
                        .parent
                        .open_isolated_file(&self.path, Path::new(self.name))?;
                    if named.map(|(_, facts)| facts) != original.map(|(_, facts)| *facts) {
                        return Err(changed());
                    }
                    Ok(())
                })();
                permission.is_ok()
            },
        )
        .map_err(io::Error::other);
        if let Err(failure) = permission {
            return Err(CleanupFailures::new(
                failure,
                identity.err().into_iter().collect(),
                "authorizing a Git record write",
            )
            .into_io_error());
        }
        let identity = identity?.ok_or_else(changed)?;
        check()?;
        let (facts, written) = read_link(&self.path, self.name)?;
        if identity != facts.identity || written != contents {
            return Err(changed());
        }
        check()
    }
}

/// Find Git's first rebase marker. Fail on an unreadable or redirected file.
pub(super) fn rebase_folder(record: &Path) -> io::Result<Option<&'static str>> {
    let root = CopyRoot::open(record)?;
    for candidate in REBASE_FOLDER_NAMES {
        let path = record.join(candidate);
        if let Some(folder) = root.folder_if_present(&path)?
            && folder
                .open_isolated_file(&path, Path::new("head-name"))?
                .is_some()
        {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}
