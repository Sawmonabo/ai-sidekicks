//! The data folder's hold: one daemon per data folder, through an exclusive lock on its lock file
//! held for the daemon's whole life and freed the moment the daemon dies. The holder writes its
//! process id beside the lock, so a refused start names it.

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use sidekicks_contracts::daemon::data::{
    DAEMON_LOCK_FILE_NAME, DAEMON_PROCESS_ID_FILE_NAME, write_data_folder_held,
};
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::daemon::secrets_place::SECRETS_REGISTER_MODE;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_platforms::{
    LeftoverSweep, read_process_start, replace_file_atomically_without_flush,
};
use sidekicks_std::mutex_lock::lock;

use super::removal::RemovalRoot;

/// How long a held lock is tried again before the start is refused: a child the holder started is
/// briefly between fork and exec sharing the lock file, until its exec closes it.
const HELD_RETRY_BOUND: Duration = Duration::from_secs(1);

/// How long between two tries of a held lock.
const HELD_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Another daemon holds the data folder; its `Display` is the refusal a person reads.
#[derive(Debug, thiserror::Error)]
pub struct HeldDataFolder {
    /// The data folder.
    pub path: PathBuf,
    /// The holder's process id as it recorded it, when the record could be read.
    pub process_id: Option<u32>,
    /// The lock's answer that showed the folder is held.
    #[source]
    pub source: io::Error,
}

impl HeldDataFolder {
    /// The `daemon.dataFolder.held` refusal a mode of the daemon's program answers while the data
    /// folder is held, naming the holder's process id when its record read.
    pub fn mode_refusal<T>(&self) -> DaemonModeOutcome<T> {
        let fields: BTreeMap<String, AnyValue> = self
            .process_id
            .map(|process_id| ("processId".to_owned(), AnyValue(process_id.into())))
            .into_iter()
            .collect();
        DaemonModeOutcome::refused(RefusalCode::DaemonDataFolderHeld, self.to_string(), fields)
    }
}

impl Display for HeldDataFolder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_data_folder_held(formatter, self.process_id)
    }
}

/// Why the data folder could not be held.
#[derive(Debug, thiserror::Error)]
pub enum DataFolderLockError {
    /// Another daemon holds it.
    #[error(transparent)]
    Held(#[from] HeldDataFolder),
    /// The lock file could not be opened or locked.
    #[error("the data folder's lock file {} could not be locked", path.display())]
    Lock {
        /// The lock file.
        path: PathBuf,
        /// The system's failure.
        #[source]
        source: io::Error,
    },
    /// The process id could not be written beside the lock.
    #[error("the daemon's process id could not be written to {}", path.display())]
    RecordProcessId {
        /// The process id file.
        path: PathBuf,
        /// The system's failure.
        #[source]
        source: io::Error,
    },
}

/// The daemon's hold on its data folder. Dropping it closes admission to new work.
/// An already scheduled mutation keeps the same lock until its worker returns.
/// The system opens the lock file close-on-exec and not inheritable, so no child holds it.
pub struct DataFolderLock {
    owner: Arc<LockOwner>,
    root: RemovalRoot,
}

// Only the lock owner admits work. A worker keeps the file open without keeping
// the owner alive, so it cannot admit another worker after shutdown.
struct LockOwner {
    file: Arc<File>,
}

/// Access to the selected folder for services that can outlive the daemon's hold.
pub struct DataFolderAccess {
    owner: Mutex<Weak<LockOwner>>,
    root: RemovalRoot,
    #[cfg(any(test, feature = "test-support"))]
    _test_lock: Option<DataFolderLock>,
}

/// One admitted operation keeps the actual lock file open, without being
/// able to admit a second operation on the original owner's behalf.
pub struct DataFolderWork {
    _file: Arc<File>,
}

impl DataFolderAccess {
    /// Start one operation while this service and the original lock owner are live.
    /// Fail after either has withdrawn access.
    pub(crate) fn admit(&self) -> io::Result<DataFolderWork> {
        let owner = lock(&self.owner)
            .upgrade()
            .ok_or(io::ErrorKind::NotConnected)?;
        Ok(DataFolderWork {
            _file: Arc::clone(&owner.file),
        })
    }

    /// End only this service's access. Other users of the original lock are unaffected.
    pub(crate) fn withdraw(&self) {
        *lock(&self.owner) = Weak::new();
    }

    /// The original directory, independent of the lifetime of its file lock.
    pub(crate) fn root(&self) -> &RemovalRoot {
        &self.root
    }

    /// Admit a blocking mutation only while the original owner is live. Give
    /// the worker the lock before scheduling it so a timeout cannot release it.
    pub(crate) async fn mutate<T: Send + 'static>(
        &self,
        work: impl FnOnce(&RemovalRoot) -> T + Send + 'static,
    ) -> io::Result<T> {
        let held = self.admit()?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = held;
            work(&root)
        })
        .await
        .map_err(io::Error::other)
    }

    /// A standalone test service has no daemon to own the lock.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(folder: &Path) -> Self {
        let lock = DataFolderLock::take(folder).expect("the test holds the data folder");
        let access = lock.downgrade();
        Self {
            _test_lock: Some(lock),
            ..access
        }
    }
}

impl DataFolderLock {
    /// Give a service access to this folder without extending the lock's lifetime.
    pub fn downgrade(&self) -> DataFolderAccess {
        DataFolderAccess {
            owner: Mutex::new(Arc::downgrade(&self.owner)),
            root: self.root.clone(),
            #[cfg(any(test, feature = "test-support"))]
            _test_lock: None,
        }
    }

    /// The original data folder held across storage operations and retries.
    pub fn root(&self) -> &RemovalRoot {
        &self.root
    }

    /// Takes the data folder at `data_folder` for this process and records its process id beside
    /// the lock; a held lock is tried again for up to a second. Fails with `Held` naming the
    /// holder's process id once it stays held, and with the system's error when the lock file
    /// cannot be opened or locked or the id cannot be written. Blocking, so it runs through
    /// `spawn_blocking`.
    pub fn take(data_folder: &Path) -> Result<Self, DataFolderLockError> {
        Self::take_with_registration_wait(data_folder, Duration::ZERO)
    }

    /// Take the lock for a system service that can start during its own installation.
    /// The move child holds it through commit or rollback. Only that invocation may
    /// extend the normal retry, and only within the startup bound. Otherwise the
    /// same failures apply as for [`Self::take`].
    pub fn take_with_registration_wait(
        data_folder: &Path,
        start_bound: Duration,
    ) -> Result<Self, DataFolderLockError> {
        let lock_path = data_folder.join(DAEMON_LOCK_FILE_NAME);
        let lock_error = |source| DataFolderLockError::Lock {
            path: lock_path.clone(),
            source,
        };
        sidekicks_platforms::wsl::check_native_storage(data_folder).map_err(lock_error)?;
        let root = RemovalRoot::open(data_folder).map_err(lock_error)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(lock_error)?;
        let started = Instant::now();
        loop {
            // Check the holder before the final lock attempt. The child can
            // exit and release the lock while its arguments are being read.
            let elapsed = started.elapsed();
            let (retry, process_id) = if elapsed < HELD_RETRY_BOUND {
                (true, None)
            } else {
                let id = read_holder_process_id(data_folder);
                (
                    elapsed < start_bound && id.is_some_and(is_registration_move),
                    id,
                )
            };
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::Error(source)) => return Err(lock_error(source)),
                Err(TryLockError::WouldBlock) if retry => thread::sleep(HELD_RETRY_INTERVAL),
                Err(TryLockError::WouldBlock) => {
                    return Err(HeldDataFolder {
                        path: data_folder.to_path_buf(),
                        process_id,
                        source: io::Error::from(io::ErrorKind::WouldBlock),
                    }
                    .into());
                }
            }
        }
        root.verify().map_err(lock_error)?;
        let process_id_path = data_folder.join(DAEMON_PROCESS_ID_FILE_NAME);
        replace_file_atomically_without_flush(
            &process_id_path,
            std::process::id().to_string().as_bytes(),
            0o666,
            LeftoverSweep::Unswept,
        )
        .map_err(|error| DataFolderLockError::RecordProcessId {
            path: process_id_path,
            source: io::Error::new(error.failure.kind(), error),
        })?;
        root.verify().map_err(lock_error)?;
        Ok(Self {
            owner: Arc::new(LockOwner {
                file: Arc::new(file),
            }),
            root,
        })
    }
}

// Recheck the current holder at each extended retry. An ordinary second
// daemon or an immediate move gets no extra wait, even after a handoff.
fn is_registration_move(process_id: u32) -> bool {
    let Ok(Some(holder)) = read_process_start(process_id) else {
        return false;
    };
    holder
        .arguments
        .iter()
        .skip(1)
        .map(String::as_str)
        .eq(SECRETS_REGISTER_MODE)
}

/// The process id the holder recorded beside the lock, or `None` when the record is missing or
/// unreadable, as when the holder has not written it yet.
fn read_holder_process_id(data_folder: &Path) -> Option<u32> {
    let path = data_folder.join(DAEMON_PROCESS_ID_FILE_NAME);
    match fs::read_to_string(&path) {
        Ok(text) => text.trim().parse().ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(
                path = %path.display(),
                "the data folder's holder left no process id"
            );
            None
        }
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                path = %path.display(),
                "the data folder's holder's process id could not be read"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use sidekicks_contracts::daemon::data::DAEMON_PROCESS_ID_FILE_NAME;

    use super::{DataFolderLock, DataFolderLockError};

    #[test]
    fn taking_the_lock_replaces_the_pid_entry_and_names_the_holder_to_a_second_caller() {
        let data_folder = tempfile::tempdir().expect("a scratch folder");
        let other_folder = tempfile::tempdir().expect("a separate scratch folder");
        let linked_file = other_folder.path().join("linked-file");
        fs::write(&linked_file, b"keep these bytes").expect("the linked file is written");
        fs::hard_link(
            &linked_file,
            data_folder.path().join(DAEMON_PROCESS_ID_FILE_NAME),
        )
        .expect("the PID entry links to the other file");

        let _holder = DataFolderLock::take(data_folder.path()).expect("the first take holds");
        assert_eq!(
            fs::read(&linked_file).expect("the linked file is read"),
            b"keep these bytes"
        );

        // On a thread of its own, so a take that waits on the holder fails the test, not hangs it.
        let (answer, answered) = mpsc::channel();
        let path = data_folder.path().to_path_buf();
        thread::spawn(move || answer.send(DataFolderLock::take(&path)).map_err(drop));
        let second = answered
            .recv_timeout(Duration::from_secs(5))
            .expect("the second take answers without waiting on the holder");
        let Err(DataFolderLockError::Held(refused)) = second else {
            panic!("the second take was not refused as held");
        };
        assert_eq!(refused.path, data_folder.path());
        assert_eq!(refused.process_id, Some(std::process::id()));
        assert_eq!(
            refused.to_string(),
            format!(
                "The background service is already running (process {}).",
                std::process::id()
            )
        );
    }
}
