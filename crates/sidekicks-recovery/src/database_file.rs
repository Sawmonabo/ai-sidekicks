//! The database file's check, repair and copies: the start's check of the file, the repair itself
//! and the readying of the fresh file it recovers into, the record of how the last run on it ended,
//! the newest backup a repair reads from, the daemon's SQLite shell that recovers a damaged file,
//! the copies aside made before any repair, the copy every copy of a file runs in, the watch that
//! stops a recovery whose shells have stalled, and the offline restore from a backup. Every child
//! it starts is the daemon's own program in a mode, ended at once by a stop.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sidekicks_store::database::{damage::damage_record_path, sibling_path};

pub mod aside_copy;
pub mod check;
pub mod copy;
pub mod fresh;
pub mod last_run;
pub mod newest_backup;
pub mod repair;
pub mod restore;
pub mod sqlite_shell;
pub(crate) mod stall_watch;

/// The suffix of the write-ahead log SQLite keeps beside a database.
pub const WRITE_AHEAD_LOG_SUFFIX: &str = "-wal";

/// The suffix of the shared-memory index SQLite keeps beside a database in write-ahead-log mode.
pub const SHARED_MEMORY_SUFFIX: &str = "-shm";

/// The suffix of the rollback journal SQLite keeps beside a database.
pub const ROLLBACK_JOURNAL_SUFFIX: &str = "-journal";

/// How long a read of the database file, the check's or a shell's, waits out another connection's
/// lock before it fails busy.
pub(crate) const READ_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How many bytes at the end of a child's error output are kept for its failure's message.
pub(crate) const ERROR_OUTPUT_KEPT_BYTES: usize = 4_096;

/// The folder the database file at `database_path` sits in; the daemon's path to it always names
/// one.
pub(crate) fn store_folder(database_path: &Path) -> &Path {
    database_path
        .parent()
        .expect("the database file's path names its folder")
}

fn sqlite_files(database: PathBuf) -> impl Iterator<Item = PathBuf> {
    aside_copy::DATABASE_COMPANION_FILE_SUFFIXES
        .into_iter()
        .chain([ROLLBACK_JOURNAL_SUFFIX, ""])
        .map(move |suffix| sibling_path(&database, suffix))
}

/// All files belonging to the active store and its repair copies after settling any restore.
pub fn database_files(database: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    [
        damage_record_path(database),
        sibling_path(database, last_run::LAST_RUN_SUFFIX),
        sibling_path(database, repair::READY_MARKER_SUFFIX),
        sibling_path(database, crate::stop_intent::STOP_INTENT_SUFFIX),
    ]
    .into_iter()
    .chain(repair::repair_files(database))
    .chain(sqlite_files(database.to_owned()))
}
