//! Git operation markers in a checkout's own git folder.

use std::io;
use std::path::Path;

use sidekicks_contracts::session::controls::events::MainCheckoutOperation;
use sidekicks_std::file::bounded_read::read_within_ceiling;

use crate::git::worktree::risks::record_in_use;

/// The file naming the commit or commits being merged.
pub(crate) const MERGE_HEAD: &str = "MERGE_HEAD";

/// The rebase folders, the merge backend's first.
pub(crate) const REBASE_FOLDER_NAMES: [&str; 2] = ["rebase-merge", "rebase-apply"];

/// Reads operation markers in the main checkout without following them or invoking Git.
/// Fails if a name cannot be inspected for a reason other than its absence.
pub fn read_main_checkout_operations(common: &Path) -> io::Result<Vec<MainCheckoutOperation>> {
    let present = |name| marker_present(common, name);
    let mut operations = Vec::new();
    if present(MERGE_HEAD)? {
        operations.push(MainCheckoutOperation::Merge);
    }
    if present(REBASE_FOLDER_NAMES[0])? || present(REBASE_FOLDER_NAMES[1])? {
        operations.push(MainCheckoutOperation::Rebase);
    }
    if present("BISECT_LOG")? {
        operations.push(MainCheckoutOperation::Bisect);
    }
    // A multi-commit revert uses the same sequencer as a cherry-pick.
    let reverting = present("REVERT_HEAD")?;
    if present("CHERRY_PICK_HEAD")? || (!reverting && present("sequencer")?) {
        operations.push(MainCheckoutOperation::CherryPick);
    }
    if reverting {
        operations.push(MainCheckoutOperation::Revert);
    }
    Ok(operations)
}

/// Automatic retirement must recognize every child of the private Git record.
/// A lock, per-worktree config, private ref or unknown entry keeps the tree.
pub(crate) async fn record_busy(record: &Path) -> io::Result<bool> {
    read_within_ceiling(record, record_in_use).await
}

fn marker_present(record: &Path, name: &str) -> io::Result<bool> {
    match std::fs::symlink_metadata(record.join(name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
