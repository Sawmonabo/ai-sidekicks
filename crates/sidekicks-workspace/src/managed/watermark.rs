//! The daemon's record of the last complete walk, separate for each filesystem.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::WslPlace;
use sidekicks_std::file::atomic_write::write_file_atomically;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::data_folder;

use super::write_watcher::ManagedWritesWatermark;

// The record, in the data folder, of the instant the chats' write watch walks from at a start.
const MANAGED_WRITES_WATERMARK_FILE_NAME: &str = "managed-workspace-writes-since";

// The record is the person's alone.
const MANAGED_WRITES_WATERMARK_MODE: u32 = 0o600;

/// The record at `path`, [`managed_writes_watermark_path`] under the daemon's home, that keeps the
/// instant the next start's walk of the chats' writes begins at.
pub struct ManagedWritesWatermarkFile {
    /// The record's path.
    pub path: PathBuf,
}

/// The record of the instant the chats' write watch walks from, in the data folder under
/// `home_folder`.
pub fn managed_writes_watermark_path(home_folder: &Path) -> PathBuf {
    data_folder(home_folder).join(MANAGED_WRITES_WATERMARK_FILE_NAME)
}

/// Reads the instant the record at `path` holds: the one the last clean stop stored, or the one
/// the last walk of the chats' writes caught up to, stored once every write it sent was recorded.
/// A missing or unreadable record reads as the epoch, so the walk reads every write; an unreadable
/// record is logged.
pub async fn read_managed_writes_watermark(path: &Path) -> SystemTime {
    match tokio::fs::read_to_string(path).await.none_if_missing() {
        Ok(Some(text)) => text.trim().parse::<u64>().map_or_else(
            |error| {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the chats' write watermark is no instant, so the chats' folders are walked \
                     whole"
                );
                UNIX_EPOCH
            },
            |nanoseconds| UNIX_EPOCH + Duration::from_nanos(nanoseconds),
        ),
        Ok(None) => UNIX_EPOCH,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the chats' write watermark could not be read, so the chats' folders are walked \
                 whole"
            );
            UNIX_EPOCH
        }
    }
}

impl ManagedWritesWatermark for ManagedWritesWatermarkFile {
    fn store(&self, distribution: Option<WslPlace>, instant: SystemTime) -> BoxFuture<'_, ()> {
        async move {
            // An instant before the epoch is stored as the epoch.
            let nanoseconds = instant.duration_since(UNIX_EPOCH).map_or(0, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            });
            if let Err(error) = write_file_atomically(
                &path_for(&self.path, distribution.as_ref()),
                nanoseconds.to_string(),
                MANAGED_WRITES_WATERMARK_MODE,
            )
            .await
            {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the chats' write watermark could not be stored, so the next start walks from \
                     an earlier instant"
                );
            }
        }
        .boxed()
    }
}

/// Distribution names can contain path separators. Only their digests enter local file names.
pub(super) fn path_for(path: &Path, distribution: Option<&WslPlace>) -> PathBuf {
    match distribution {
        None => path.to_owned(),
        Some(place) => path.with_added_extension(base16ct::lower::encode_string(&Sha256::digest(
            place.distro.as_str().as_bytes(),
        ))),
    }
}
