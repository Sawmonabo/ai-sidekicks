//! The folder an account read of a provider runs on: made under the daemon's data folder for the
//! one read and removed once the read has answered or been dropped.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{HeldFolder, PathRules, check_no_nested_mounts, real_path, remove_tree};
use sidekicks_std::file::run_on_blocking_thread;

use crate::driver::contract::error::DriverError;
use crate::wsl::GuestHome;

/// A temporary working folder owned by one account operation, removed when the owner drops.
pub struct ReadFolder {
    path: PathBuf,
    selected: Option<Arc<Selection>>,
}

// Hold the host entry continuously, including for a path projected into a distribution.
struct Selection {
    host_path: PathBuf,
    held: HeldFolder,
}

impl Selection {
    fn remove(&self) -> io::Result<()> {
        self.held.require_named_entry(&self.host_path)?;
        check_no_nested_mounts(&real_path(&self.host_path)?)?;
        self.held.require_named_entry(&self.host_path)?;
        remove_tree(&self.host_path)
    }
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
        // Build the owner on the blocking thread. If the caller disappears while the
        // directory is being made, dropping its result still runs the same cleanup.
        let host_root = guest.map_or_else(|| root.to_owned(), |guest| guest.host_path(root));
        run_on_blocking_thread(move || {
            std::fs::create_dir_all(&host_root)?;
            let mut parent = host_root;
            let mut held = HeldFolder::open(&parent)?;
            let children = host_path
                .strip_prefix(&parent)
                .map_err(|_| io::ErrorKind::InvalidInput)?
                .to_owned();
            let mut parts = children.iter().peekable();
            while let Some(name) = parts.next() {
                match held.create_private_child(&parent, name) {
                    Ok(()) => {}
                    Err(error)
                        if parts.peek().is_some()
                            && error.kind() == io::ErrorKind::AlreadyExists =>
                    {
                        held.require_named_entry(&parent)?;
                    }
                    Err(error) => return Err(error),
                }
                parent.push(name);
                held = HeldFolder::open(&parent)?;
                held.require_named_entry(&parent)?;
            }
            Ok(Self {
                path,
                selected: Some(Arc::new(Selection { host_path, held })),
            })
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The folder in the provider's path spelling.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Require the original folder at its selected name. Fails on a replacement,
    /// a link, a missing folder or an unreadable entry.
    pub async fn verify(&self) -> Result<(), DriverError> {
        let selected = Arc::clone(self.selected.as_ref().expect("the read owns its folder"));
        run_on_blocking_thread(move || selected.held.require_named_entry(&selected.host_path))
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// Removes this operation's folder before its owner releases the account.
    pub async fn remove(mut self) {
        let selected = self.selected.take().expect("the read owns its folder");
        let removed = run_on_blocking_thread(move || selected.remove()).await;
        log_unremoved(removed.map_err(io::Error::from));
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
    let verified = held.verify().await;
    held.remove().await;
    verified?;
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
        let Some(folder) = self.selected.take() else {
            return;
        };
        let remove = move || log_unremoved(folder.remove());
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
