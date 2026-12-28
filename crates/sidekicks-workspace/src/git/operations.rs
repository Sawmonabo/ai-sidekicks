//! Git operation markers in a checkout's own git folder.

use std::io;
use std::path::Path;

use sidekicks_contracts::session::controls::events::MainCheckoutOperation;
use sidekicks_std::file::bounded_read::read_within_ceiling;

use crate::git::worktree::reads::RECORD_LOCK_FILE_NAME;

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

/// Check operation markers and transient locks on the owning disk in one read. Any
/// unreadable file must prevent automatic retirement, including during a bisect start.
pub(crate) async fn record_busy(record: &Path) -> io::Result<bool> {
    read_within_ceiling(record, |record| {
        Ok(!read_main_checkout_operations(record)?.is_empty()
            || marker_present(record, "BISECT_START")?
            || marker_present(record, "index.lock")?
            || marker_present(record, "HEAD.lock")?
            || marker_present(record, RECORD_LOCK_FILE_NAME)?)
    })
    .await
}

fn marker_present(record: &Path, name: &str) -> io::Result<bool> {
    match std::fs::symlink_metadata(record.join(name)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
