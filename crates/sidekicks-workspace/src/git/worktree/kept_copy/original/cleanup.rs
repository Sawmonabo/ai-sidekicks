//! Complete a retired checkout only while the original pointer still owns
//! the selected name. A missing Git record never grants a new selection.

use std::io;
use std::path::Path;

use sidekicks_platforms::{HeldFolder, entry_identity};
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{Checkout, WorktreeSource, changed};
use crate::git::GIT_ENTRY_NAME;
use crate::git::worktree::put_back::placement::Payload;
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

    /// Finish an interrupted unregister only when the original links are
    /// the sole remaining entries. Blocks and refuses any new name.
    pub(in crate::git::worktree) fn finish_record(&self, tree: &Path) -> io::Result<()> {
        let registration = &self.registered.registration;
        let path = registration.record_path(&self.registered.common)?;
        if real_location(&self.record)? != path {
            return Err(changed());
        }
        if entry_identity(&path).none_if_missing()?.is_none() {
            return Ok(());
        }
        self.require_pointer(tree)?;
        require_only_pointer(tree)?;
        registration.require_record_remnant(&path)?;
        self.original.links.check(&path, false)?;
        let record = Payload::cleanup_record(&path)?;
        registration.require_record_remnant(&path)?;
        self.original.links.check(&path, false)?;
        record.remove_remaining_links(tree, self)
    }

    /// Finish an unregistered tree, including after interruption. Only the
    /// original pointer may remain. Never select a new directory by name.
    pub(in crate::git::worktree) fn finish_checkout(
        &self,
        tree: &Path,
        held: &HeldFolder,
    ) -> io::Result<()> {
        let registration = &self.registered.registration;
        let expected = registration.record_path(&self.registered.common)?;
        let require_absent = || {
            if entry_identity(&expected).none_if_missing()?.is_some()
                || real_location(&self.record)? != expected
            {
                return Err(changed());
            }
            Ok(())
        };
        require_absent()?;
        held.require_named_entry(tree)?;
        let name = Path::new(GIT_ENTRY_NAME);
        if let Some((file, facts)) = held.open_isolated_file(tree, name)? {
            self.require_pointer(tree)?;
            require_only_pointer(tree)?;
            if facts.identity != self.original.checkout.git_file.identity
                || !held.remove_regular_file_while(tree, name, &file, || {
                    require_absent()?;
                    self.require_pointer(tree)?;
                    Ok(true)
                })?
            {
                return Err(changed());
            }
        } else {
            // No continuous handle survives a crash. A disk that cannot
            // distinguish a reused directory number has lost its proof.
            registration.require_missing_pointer(tree, None)?;
        }
        held.remove_empty(tree)
    }
}

/// Check the last child immediately before unregistering, and again before
/// removing the link. Fail on an additional name or an incomplete listing.
pub(in crate::git::worktree) fn require_only_pointer(tree: &Path) -> io::Result<()> {
    let mut names = HeldFolder::open_stored(tree, tree)?.entry_names()?;
    if names.next().transpose()?.as_deref() != Some(std::ffi::OsStr::new(GIT_ENTRY_NAME))
        || names.next().transpose()?.is_some()
    {
        return Err(changed());
    }
    Ok(())
}
