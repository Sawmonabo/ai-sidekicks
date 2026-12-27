//! Complete a retired checkout only while the original pointer still owns
//! the selected name. A missing Git record never grants a new selection.

use std::io;
use std::path::Path;

use sidekicks_platforms::HeldFolder;
use sidekicks_std::file::real_location::real_location;

use super::{Checkout, WorktreeSource, changed};
use crate::git::GIT_ENTRY_NAME;
use crate::git::worktree::reads::{parse_git_file, read_pointer_here};

impl WorktreeSource {
    /// Recheck both ends while deleting checkout entries. Blocks and
    /// refuses a replacement record or a changed backlink.
    pub(in crate::git::worktree) fn require_linked_checkout(&self, tree: &Path) -> io::Result<()> {
        self.original.require(tree, &self.record)?;
        self.require_pointer(tree)
    }

    /// Require the same checkout and the exact Git pointer before removing
    /// any child. Blocks and fails on a replaced checkout or pointer.
    pub(in crate::git::worktree) fn require_pointer(&self, tree: &Path) -> io::Result<()> {
        self.registered.registration.require_checkout(tree)?;
        let path = tree.join(GIT_ENTRY_NAME);
        let bytes = read_pointer_here(&path)?.ok_or_else(changed)?;
        let named = parse_git_file(&path, &bytes)?.ok_or_else(changed)?;
        if self.original.checkout != Checkout::read(tree)?
            || real_location(&named)?
                != self
                    .registered
                    .registration
                    .record_path(&self.registered.common)?
        {
            return Err(changed());
        }
        Ok(())
    }
}

/// Check the last child immediately before unregistering, and again before
/// removing the link. Fail on an additional name or an incomplete listing.
pub(in crate::git::worktree) fn require_only_entry(tree: &Path, name: &Path) -> io::Result<()> {
    let mut names = HeldFolder::open_stored(tree, tree)?.entry_names()?;
    if names.next().transpose()?.as_deref() != Some(name.as_os_str())
        || names.next().transpose()?.is_some()
    {
        return Err(changed());
    }
    Ok(())
}
