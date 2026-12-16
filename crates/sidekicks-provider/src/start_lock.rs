//! A provider's whole-file service start lock, taken where the service runs.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::Duration;

/// How often a waiting start asks the operating system for the lock again.
const START_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Holds the provider's start lock until the file is dropped. Fails at the deadline or on I/O.
pub async fn take_start_lock(path: &Path, deadline: Duration) -> io::Result<File> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(folder)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let wait = async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok::<(), io::Error>(()),
                Err(TryLockError::WouldBlock) => {
                    tokio::time::sleep(START_LOCK_RETRY_INTERVAL).await;
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    };
    tokio::time::timeout(deadline, wait)
        .await
        .map_err(|_elapsed| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "The provider's start lock was not free within the start's deadline",
            )
        })??;
    Ok(file)
}
