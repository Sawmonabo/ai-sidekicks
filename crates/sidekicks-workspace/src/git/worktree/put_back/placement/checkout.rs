//! Select a retired checkout and its Git record before the last risk read.
//! Names such as index and index.lock are ordinary files inside the checkout.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

use sidekicks_platforms::{DirectoryIdentity, check_no_nested_mounts, real_path};

use super::{Contents, EntryStamp, Payload, changed, read_selection};
use crate::git::GIT_ENTRY_NAME;
use crate::git::turn_snapshot::capture_steps::index_lock_path;
use crate::git::worktree::kept_copy::original::WorktreeSource;
use crate::git::worktree::kept_copy::original::cleanup::require_only_pointer;
use crate::git::worktree::reads::{
    RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME, RECORD_LOCK_FILE_NAME,
};
use crate::git::worktree::tree_records::INDEX_FILE_NAME;
use crate::git::worktree::tree_records::ownership::link_facts;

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
    /// refuses a writer's lock or an active file watch.
    pub(in crate::git::worktree) fn cleanup_record(record: &Path) -> io::Result<Self> {
        let identity = DirectoryIdentity::read(record)?;
        check_no_nested_mounts(&real_path(record)?)?;
        let mut payload = Self::read(record, identity, Contents::CleanupRecord)?;
        payload.require_index(record)?;
        // Reverse removal leaves the Git links and HEAD in place until
        // the payload and index have been removed.
        payload
            .entries
            .sort_by_key(|child| match child.relative.to_str() {
                Some(RECORD_COMMONDIR_FILE_NAME) => 0,
                Some(RECORD_GITDIR_FILE_NAME) => 1,
                Some("HEAD") => 2,
                Some(INDEX_FILE_NAME) => 3,
                _ => 4,
            });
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
        source: &WorktreeSource,
        record: Self,
    ) -> io::Result<()> {
        let path = &source.record;
        record.require_index(path)?;
        self.remove_children(root, |_| source.require_linked_checkout(root))?;
        source.require_linked_checkout(root)?;
        require_only_pointer(root)?;
        record.require_index(path)?;
        record.remove_record(root, source)?;
        source.finish_checkout(root, &self.folder)
    }

    /// Only the original links may survive a cut after HEAD was removed.
    /// Blocks and fails on any other name or a changed link.
    pub(in crate::git::worktree) fn remove_remaining_links(
        self,
        root: &Path,
        source: &WorktreeSource,
    ) -> io::Result<()> {
        if self.entries.iter().any(|child| {
            !matches!(
                child.relative.to_str(),
                Some(RECORD_COMMONDIR_FILE_NAME | RECORD_GITDIR_FILE_NAME)
            )
        }) {
            return Err(changed());
        }
        self.remove_record(root, source)
    }

    fn remove_record(mut self, root: &Path, source: &WorktreeSource) -> io::Result<()> {
        let path = &source.record;
        self.remove_children(path, |_| {
            source.require_pointer(root)?;
            require_only_pointer(root)
        })?;
        self.folder.remove_empty(path)
    }
}
