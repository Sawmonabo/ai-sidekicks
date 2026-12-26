//! Seed a private index from Git's own reading of selected entries, including
//! split and unborn indexes. Publication rechecks the seed under Git's lock.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_platforms::{
    FileFacts, RegularFileOpen, file_facts_of, file_mode_of, open_regular_file,
};
use sidekicks_std::file::checked_file_digest;

use super::PatchError;
use crate::git::index_objects::{read_git_mode, read_stage_entry};
use crate::git::process::{GitCall, GitRunner, background_read};
use crate::git::turn_snapshot::capture::split_nul_terminated_listing_bytes;
use crate::git::turn_snapshot::capture_steps::IndexLock;
use crate::git::turn_snapshot::command_capture::{
    RawChange, TreeChange, TreeEntry, read_raw_change,
};
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::reads::read_tree_git_folder;

#[derive(Default, Clone)]
pub(super) struct Index {
    pub(super) merged: BTreeMap<FilesystemPath, TreeEntry>,
    pub(super) conflicts: BTreeSet<FilesystemPath>,
}

pub(super) struct Seed {
    pub(super) live: LiveIndex,
    pub(super) index: Index,
    pub(super) listing: Vec<u8>,
}

#[derive(PartialEq, Eq)]
pub(super) struct LiveIndex {
    path: PathBuf,
    signature: Option<(FileFacts, String)>,
}

impl LiveIndex {
    fn observe(path: PathBuf) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let signature = match open_regular_file(parent, Path::new("index"))? {
            RegularFileOpen::Gone => None,
            RegularFileOpen::Opened(file) => {
                let facts = file_facts_of(&file)?;
                let digest = checked_file_digest(&file, facts, file_mode_of(&file)?)?
                    .ok_or(io::ErrorKind::InvalidData)?;
                Some((facts, digest))
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        Ok(Self { path, signature })
    }

    pub(super) fn lock(&self) -> io::Result<IndexLock> {
        let guard = IndexLock::take(&self.path)?;
        if *self != Self::observe(self.path.clone())? {
            return Err(io::Error::other("The staged files changed."));
        }
        guard.require_owned()?;
        Ok(guard)
    }
}

pub(super) async fn seed(
    git: &GitRunner,
    source: &CheckoutSource,
    names: &BTreeSet<FilesystemPath>,
) -> Result<Seed, PatchError> {
    let root = &source.checkout_root;
    let path = read_tree_git_folder(git, None, root).await?.join("index");
    let live = tokio::task::spawn_blocking(move || LiveIndex::observe(path))
        .await
        .map_err(io::Error::other)??;
    // A private checkout also needs the tracked attributes above each path.
    let mut requested = names.clone();
    for name in names {
        for (at, _) in name.as_str().match_indices('/') {
            requested.insert(FilesystemPath::new(format!(
                "{}/.gitattributes",
                &name.as_str()[..at]
            ))?);
        }
    }
    requested.insert(FilesystemPath::new(".gitattributes".to_owned())?);
    let mut args = background_read(
        root,
        &["--literal-pathspecs", "ls-files", "--stage", "-z", "--"],
    );
    args.extend(requested.iter().map(|p| OsString::from(p.as_str())));
    let answer = git
        .run(
            None,
            GitCall::read(args).with_environment("GIT_ALLOW_PROTOCOL", ""),
        )
        .await?;
    if !answer.stderr.is_empty() || !answer.stdout.is_empty() && !answer.stdout.ends_with(&[0]) {
        return Err(PatchError::Path);
    }
    let path = live.path.clone();
    if live
        != tokio::task::spawn_blocking(move || LiveIndex::observe(path))
            .await
            .map_err(io::Error::other)??
    {
        return Err(PatchError::Rejected("The staged files changed.".to_owned()));
    }
    let mut index = Index::default();
    let mut listing = Vec::new();
    for row in split_nul_terminated_listing_bytes(&answer.stdout) {
        let entry = read_stage_entry(row).ok_or(PatchError::Path)?;
        let name = FilesystemPath::new(
            std::str::from_utf8(entry.path)
                .map_err(io::Error::other)?
                .to_owned(),
        )?;
        if !requested.contains(&name) {
            continue;
        }
        if entry.stage != 0 {
            if index.merged.contains_key(&name) {
                return Err(PatchError::Path);
            }
            index.conflicts.insert(name);
            continue;
        }
        let value = TreeEntry {
            mode: read_git_mode(entry.mode.as_bytes()).ok_or(PatchError::Path)?,
            object: entry.object,
        };
        if value.is_regular_file() {
            listing.extend_from_slice(row);
            listing.push(0);
        }
        if index.conflicts.contains(&name) || index.merged.insert(name, value).is_some() {
            return Err(PatchError::Path);
        }
    }
    Ok(Seed {
        live,
        index,
        listing,
    })
}

impl Index {
    // Only accept Git changes within the selected set. A deleted source must
    // actually be gone and a conflict must have a regular file before use.
    pub(super) fn changes(
        &mut self,
        mut output: &[u8],
        selected: &BTreeSet<FilesystemPath>,
    ) -> Result<(), PatchError> {
        while !output.is_empty() {
            let (name, after, conflict) =
                match read_raw_change(&mut output, None).map_err(io::Error::other)? {
                    RawChange::Unmerged(bytes) => (
                        std::str::from_utf8(bytes)
                            .map_err(io::Error::other)?
                            .to_owned(),
                        None,
                        true,
                    ),
                    RawChange::Tree(change) => {
                        let name = change.path().to_str().ok_or(PatchError::Path)?.to_owned();
                        let after = match change {
                            TreeChange::Deleted { .. } => None,
                            TreeChange::Added { after, .. }
                            | TreeChange::Modified { after, .. }
                            | TreeChange::TypeChanged { after, .. } => Some(after),
                        };
                        (name, after, false)
                    }
                };
            let name = FilesystemPath::new(name)?;
            if !selected.contains(&name) {
                return Err(PatchError::Path);
            }
            self.merged.remove(&name);
            if let Some(entry) = after {
                self.merged.insert(name, entry);
            } else if conflict {
                self.conflicts.insert(name);
            }
        }
        Ok(())
    }
}

pub(crate) async fn drained(
    git: &GitRunner,
    source: &CheckoutSource,
    work: &OwnerFolderWork,
) -> io::Result<()> {
    source.verify_bound(git, None).await?;
    let path = read_tree_git_folder(git, None, &source.checkout_root)
        .await
        .map_err(io::Error::other)?
        .join("index");
    let source = source.clone();
    let owner = work.clone();
    work.run_under_index_lock(move || {
        source.require_original()?;
        if owner.is_cut() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        IndexLock::take(&path)?.release()
    })
    .await?
}
