//! The folder an account read of a provider runs on: made under the daemon's data folder for the
//! one read and removed once the read has answered or been dropped.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{PathRules, remove_tree};
use sidekicks_std::file::remove_tree_awaited;

use crate::driver::contract::error::DriverError;
use crate::wsl::GuestHome;

/// A temporary working folder owned by one account operation, removed when the owner drops.
pub struct ReadFolder {
    path: PathBuf,
    host_path: Option<PathBuf>,
}

impl ReadFolder {
    /// Makes a fresh folder on the provider's disk. Only the host path is used for cleanup.
    pub async fn create(
        data_folder: &Path,
        guest: Option<&GuestHome>,
        reads_folder: &[&str],
    ) -> Result<Self, DriverError> {
        let root = guest.map_or(data_folder, |guest| guest.data.as_path());
        let folder = compose_reads_folder(root, reads_folder).join(mint_uuid_v7().to_string());
        let (path, host_path) = match guest {
            Some(guest) => {
                let local = PathBuf::from(PathRules::NATIVE.posix_form(&folder));
                let host = guest.host_path(&local);
                (local, host)
            }
            None => (folder.clone(), folder),
        };
        tokio::fs::create_dir_all(&host_path)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        Ok(Self {
            path,
            host_path: Some(host_path),
        })
    }

    /// The folder in the provider's path spelling.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes this operation's folder before its owner releases the account.
    pub async fn remove(mut self) {
        let path = self
            .host_path
            .take()
            .expect("the read owns its folder until cleanup");
        log_unremoved(remove_tree_awaited(&path).await);
    }
}

/// Runs one account read in a fresh folder on the provider's disk and passes its local path.
/// The host removes the folder on completion or cancellation, logging a failed cleanup.
pub async fn run_in_read_folder<Answer>(
    data_folder: &Path,
    guest: Option<&GuestHome>,
    reads_folder: &[&str],
    read: impl AsyncFnOnce(&Path) -> Result<Answer, DriverError>,
) -> Result<Answer, DriverError> {
    let held = ReadFolder::create(data_folder, guest, reads_folder).await?;
    let answer = read(held.path()).await;
    held.remove().await;
    answer
}

/// The folder in `data_folder` that holds each read's own folder under `reads_folder`.
pub fn compose_reads_folder(data_folder: &Path, reads_folder: &[&str]) -> PathBuf {
    reads_folder
        .iter()
        .fold(data_folder.to_path_buf(), |folder, name| folder.join(name))
}

impl Drop for ReadFolder {
    fn drop(&mut self) {
        let Some(folder) = self.host_path.take() else {
            return;
        };
        let remove = move || log_unremoved(remove_tree(&folder));
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            // Dropped off the runtime, where a blocking removal holds no task up.
            Err(_outside_runtime) => remove(),
        }
    }
}

// Logs a removal that failed; the folder's path stays out of the log, since it names the
// person's home.
fn log_unremoved(removed: io::Result<()>) {
    if let Err(error) = removed {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "an account read's folder could not be removed"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{compose_reads_folder, run_in_read_folder};
    use crate::driver::stand_in_providers::STAND_IN_PROVIDERS;

    // A read the bound drops mid-read leaves no folder behind. Killed by the drop's removal taken
    // away, which leaves the folder and the file the read wrote in it.
    #[tokio::test]
    async fn a_dropped_read_leaves_no_folder() {
        let data_folder = tempfile::tempdir().expect("a data folder");
        let reads_folder = [STAND_IN_PROVIDERS[0].id, "window-start"];

        let dropped = tokio::time::timeout(
            Duration::from_millis(100),
            run_in_read_folder(data_folder.path(), None, &reads_folder, async |folder| {
                tokio::fs::write(folder.join("session.jsonl"), b"{}")
                    .await
                    .expect("the read writes into its folder");
                std::future::pending::<Result<(), _>>().await
            }),
        )
        .await;
        assert!(dropped.is_err(), "the read never answers");

        let reads = compose_reads_folder(data_folder.path(), &reads_folder);
        let mut left = 1;
        for _ in 0..500 {
            left = std::fs::read_dir(&reads)
                .expect("the reads' folder stays")
                .count();
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(left, 0, "the dropped read's folder is removed");
    }
}
