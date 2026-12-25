//! A provider's whole-file service start lock, taken where the service runs.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use sidekicks_platforms::PrivateFileLock;
use tokio_util::sync::CancellationToken;

/// Holds the provider's start lock until dropped. Fails at the deadline or on I/O.
pub async fn take_start_lock(path: &Path, deadline: Duration) -> io::Result<PrivateFileLock> {
    let path = path.to_owned();
    let until = Instant::now()
        .checked_add(deadline)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let lock = tokio::task::spawn_blocking(move || PrivateFileLock::acquire(&path, until, &cancel));
    tokio::time::timeout(deadline, lock)
        .await
        .map_err(|_elapsed| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "The provider's start lock was not free within the start's deadline",
            )
        })??
}
