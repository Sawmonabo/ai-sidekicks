//! Select a retired checkout and its Git record before the last risk read.
//! Names such as index and index.lock are ordinary files inside the checkout.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_platforms::{
    DirectoryIdentity, FileFacts, HeldFolder, check_no_nested_mounts, entry_identity, file_mode_of,
    real_path,
};
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::file::{checked_file_digest, run_on_blocking_thread};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{Contents, EntryStamp, Payload, Pointer, changed};
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::capture_steps::index_lock_path;
use crate::git::worktree::kept_copy::original::WorktreeSource;
use crate::git::worktree::kept_copy::original::cleanup::require_only_entry;
use crate::git::worktree::reads::{
    RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
use crate::git::worktree::risks::record_in_use;
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::ownership::link_facts;

// Unregister HEAD first so a cut at any later point can use the same
// recorded selection without relying on another Git command.
const FINAL_RECORD_FILES: [&str; 3] = ["HEAD", RECORD_GITDIR_FILE_NAME, RECORD_COMMONDIR_FILE_NAME];

/// Selected before the first unlink and retained through interrupted cleanup.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct CleanupSource {
    /// Original checkout, registration, pointer and record links.
    pub(crate) source: WorktreeSource,
    pointer: Pointer,
    record: [Pointer; 3],
}

/// Keep the actual pointer out of the removal list. Fail on an ambiguous
/// spelling or a folder in its place before walking any children.
pub(super) fn is_pointer(root: &Path, name: &OsStr) -> io::Result<bool> {
    let pointer = OsStr::new(GIT_ENTRY_NAME);
    if name == pointer {
        EntryStamp::regular(&root.join(name))?;
        return Ok(true);
    }
    if name.eq_ignore_ascii_case(pointer)
        && sidekicks_platforms::entry_identity(&root.join(name))?.identity
            == EntryStamp::regular(&root.join(pointer))?.identity
    {
        return Err(changed());
    }
    Ok(false)
}

/// Identify a selected file through its lock rename. Fail on an unsafe open.
pub(super) fn read_selection(folder: &Path, relative: &Path) -> io::Result<Option<Pointer>> {
    let held = HeldFolder::open_stored(folder, folder)?;
    let Some((file, staged)) = held.open_isolated_file(folder, relative)? else {
        return Ok(None);
    };
    selected_file(&folder.join(relative), &file, staged).map(Some)
}

/// Bind the bytes and mode of a held file. Fail if its name changed.
pub(super) fn selected_file(path: &Path, file: &File, staged: FileFacts) -> io::Result<Pointer> {
    let mode = file_mode_of(file)?;
    let mut digest = Sha256::new();
    digest.update(mode.to_le_bytes());
    digest.update(checked_file_digest(file, staged, mode)?.ok_or_else(changed)?);
    if EntryStamp::regular(path)?.identity != staged.identity {
        return Err(changed());
    }
    Ok(Pointer {
        staged,
        digest: digest.finalize().into(),
    })
}

impl Payload {
    /// Select every checkout child except the Git pointer. Blocks and
    /// fails on an unreadable or unstable selection.
    pub(in crate::git::worktree) fn checkout(root: &Path) -> io::Result<Self> {
        let identity = DirectoryIdentity::read(root)?;
        check_no_nested_mounts(&real_path(root)?)?;
        Self::read(root, identity, Contents::Checkout)
    }

    /// Digest of the selected entries in their original order.
    pub(in crate::git::worktree) fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Select the original Git files before reading the index. Blocks and
    /// refuses a writer's lock. Only a preview may omit the live file watch.
    pub(in crate::git::worktree) fn cleanup_record(
        record: &Path,
        preview: bool,
    ) -> io::Result<Self> {
        let identity = DirectoryIdentity::read(record)?;
        check_no_nested_mounts(&real_path(record)?)?;
        let mut payload = Self::read(record, identity, Contents::CleanupRecord { preview })?;
        payload.require_index(record)?;
        // Publication handles the index separately. A retirement must bind
        // that exact file, too, even if its staged entries still read the same.
        let mut digest = Sha256::new();
        digest.update(payload.digest);
        digest.update(serde_json::to_vec(&payload.index).map_err(io::Error::other)?);
        payload.digest = digest.finalize().into();
        // The final three files use the durable selection, after the
        // payload and index. Reverse removal keeps the index until last.
        payload.entries.retain(|child| {
            !FINAL_RECORD_FILES
                .iter()
                .any(|name| child.relative == Path::new(name))
        });
        payload
            .entries
            .sort_by_key(|child| child.relative != Path::new(INDEX_FILE_NAME));
        Ok(payload)
    }

    fn require_index(&self, record: &Path) -> io::Result<()> {
        let index = Path::new(INDEX_FILE_NAME);
        if link_facts(record, RECORD_LOCK_FILE_NAME)?.is_some()
            || read_selection(record, &index_lock_path(index))?.is_some()
            || read_selection(record, index)?.map(|file| (false, file)) != self.index
        {
            return Err(changed());
        }
        Ok(())
    }

    /// Remove only the entries approved by the risk read, retaining the
    /// original checkout and pointer through unregister. Blocks on disk.
    pub(in crate::git::worktree) fn remove_checkout(
        mut self,
        root: &Path,
        cleanup: &CleanupSource,
        mut record: Self,
        merged: bool,
    ) -> io::Result<()> {
        let source = &cleanup.source;
        let path = &source.record;
        cleanup.require_original(root, &self.folder, &record.folder)?;
        let verify = || {
            if merged {
                if record_in_use(path)?
                    || Self::cleanup_record(path, false)?.digest != record.digest
                {
                    return Err(changed());
                }
                Ok(())
            } else {
                record.require_index(path)
            }
        };
        let stamps = if merged {
            Some((
                EntryStamp::folder(path)?,
                EntryStamp::regular(&path.join("HEAD"))?,
            ))
        } else {
            None
        };
        verify()?;
        // Host approval can wait on process checks and the retirement write.
        // Check every checkout entry again on this disk before unlinking any.
        if merged {
            if Self::checkout(root)?.digest != self.digest {
                return Err(changed());
            }
            cleanup.require_original(root, &self.folder, &record.folder)?;
        }
        self.remove_children(root, |_| {
            source.require_linked_checkout(root)?;
            // An added lock or private ref changes its parent. No selected record
            // entry may change while we are still removing checkout files.
            if let Some((stamp, head)) = stamps {
                if EntryStamp::folder(path)? != stamp
                    || EntryStamp::regular(&path.join("HEAD"))? != head
                {
                    return Err(changed());
                }
                for child in &record.entries {
                    if EntryStamp::read(&entry_identity(&path.join(&child.relative))?)?
                        != child.stamp
                    {
                        return Err(changed());
                    }
                }
            }
            Ok(())
        })?;
        source.require_linked_checkout(root)?;
        require_only_entry(root, Path::new(GIT_ENTRY_NAME))?;
        verify()?;
        record.remove_children(path, |_| {
            if merged && record_in_use(path)? {
                return Err(changed());
            }
            source.require_linked_checkout(root)?;
            require_only_entry(root, Path::new(GIT_ENTRY_NAME))
        })?;
        cleanup.finish(root, &self.folder)
    }
}

impl CleanupSource {
    /// Read the original final files on their owning disk. Fail if a link
    /// changed, a payload is missing or the selection cannot be read.
    pub(in crate::git::worktree) async fn select(
        source: WorktreeSource,
        root: PathBuf,
    ) -> io::Result<Self> {
        run_on_blocking_thread(move || {
            source.require_linked_checkout(&root)?;
            let pointer = read_selection(&root, Path::new(GIT_ENTRY_NAME))?.ok_or_else(changed)?;
            let [head, gitdir, common] = FINAL_RECORD_FILES
                .map(|name| read_selection(&source.record, Path::new(name))?.ok_or_else(changed));
            source.require_linked_checkout(&root)?;
            Ok(Self {
                source,
                pointer,
                record: [head?, gitdir?, common?],
            })
        })
        .await
        .map_err(io::Error::from)
    }

    // Preflight the claims before removing any checkout content. A directory
    // writable by another account cannot safely hold an in-place POSIX claim.
    fn require_original(
        &self,
        tree: &Path,
        checkout: &HeldFolder,
        record: &HeldFolder,
    ) -> io::Result<()> {
        let check = |held: &HeldFolder, folder: &Path, name: &str, expected: Pointer| {
            let name = Path::new(name);
            if held
                .retiring_file_name(folder, name, expected.staged)?
                .as_deref()
                != Some(name)
                || read_selection(folder, name)? != Some(expected)
            {
                return Err(changed());
            }
            Ok(())
        };
        check(checkout, tree, GIT_ENTRY_NAME, self.pointer)?;
        for (name, expected) in FINAL_RECORD_FILES.into_iter().zip(self.record) {
            check(record, &self.source.record, name, expected)?;
        }
        Ok(())
    }

    // Verify the entire surviving set before changing any name. A crash
    // can leave one selected file at its claim, or already unlinked.
    fn finish_record(&self, tree: &Path) -> io::Result<()> {
        let source = &self.source;
        let registration = &source.registered.registration;
        let path = registration.record_path(&source.registered.common)?;
        if real_location(&source.record)? != path {
            return Err(changed());
        }
        if entry_identity(&path).none_if_missing()?.is_none() {
            return Ok(());
        }
        let require_tree = || {
            source.require_pointer(tree)?;
            require_only_entry(tree, Path::new(GIT_ENTRY_NAME))
        };
        require_tree()?;
        let held = HeldFolder::open_stored(&path, &path)?;
        registration.require_record_remnant(&path, &held)?;
        let mut names = HeldFolder::open_stored(&path, &path)?
            .entry_names()?
            .take(FINAL_RECORD_FILES.len() + 1)
            .collect::<io::Result<Vec<_>>>()?;
        let mut selected = Vec::new();
        for (name, expected) in FINAL_RECORD_FILES.into_iter().zip(self.record) {
            let name = Path::new(name);
            let Some(actual) = held.retiring_file_name(&path, name, expected.staged)? else {
                continue;
            };
            let index = names
                .iter()
                .position(|entry| entry == actual.as_os_str())
                .ok_or_else(changed)?;
            names.swap_remove(index);
            selected.push((name, expected, actual));
        }
        if !names.is_empty() {
            return Err(changed());
        }
        for (index, (name, expected, original)) in selected.iter().enumerate() {
            if !held.remove_retiring_file(&path, name, expected.staged, |actual, file, facts| {
                require_tree()?;
                registration.require_record_remnant(&path, &held)?;
                let remaining = &selected[index..];
                let names = HeldFolder::open_stored(&path, &path)?
                    .entry_names()?
                    .take(remaining.len() + 1)
                    .collect::<io::Result<Vec<_>>>()?;
                if actual != original.as_path()
                    || names.len() != remaining.len()
                    || remaining
                        .iter()
                        .any(|(_, _, entry)| !names.iter().any(|name| name == entry.as_os_str()))
                    || selected_file(&path.join(actual), file, facts)?.digest != expected.digest
                {
                    return Err(changed());
                }
                Ok(())
            })? {
                return Err(changed());
            }
        }
        held.remove_empty(&path)
    }

    /// Finish unregistering the exact original record and remove the Git
    /// pointer last. Blocks and refuses any new occupant or changed file.
    pub(in crate::git::worktree) fn finish(
        &self,
        tree: &Path,
        held: &HeldFolder,
    ) -> io::Result<()> {
        self.finish_record(tree)?;
        let source = &self.source;
        let registration = &source.registered.registration;
        let expected = registration.record_path(&source.registered.common)?;
        let require_absent = || {
            if entry_identity(&expected).none_if_missing()?.is_some()
                || real_location(&source.record)? != expected
            {
                return Err(changed());
            }
            Ok(())
        };
        require_absent()?;
        held.require_named_entry(tree)?;
        let name = Path::new(GIT_ENTRY_NAME);
        let removed =
            held.remove_retiring_file(tree, name, self.pointer.staged, |actual, file, facts| {
                require_absent()?;
                require_only_entry(tree, actual)?;
                if selected_file(&tree.join(actual), file, facts)?.digest != self.pointer.digest {
                    return Err(changed());
                }
                if actual == name {
                    source.require_pointer(tree)
                } else {
                    // Only the exact claimed pointer can prove an ambiguous directory.
                    registration.require_missing_pointer(tree, Some(held))
                }
            })?;
        if !removed {
            registration.require_missing_pointer(tree, None)?;
        }
        held.remove_empty(tree)
    }
}
