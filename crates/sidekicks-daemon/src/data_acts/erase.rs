//! `Erase all data`: the keychain is checked first, so a locked or unusable one refuses the erase
//! with nothing changed; then every sign-in under way ends, every account home the erase deletes
//! signs out through its provider's own sign-out, listed, removed and unfinished ones alike, while
//! the services still serve. The daemon tries the hosted revocations, removes each session's
//! folder on another volume and its user folder once empty, and reports each account failure
//! and folder left, since no row names it once the store is gone. Then, in order, every run
//! and shell stops as Runtime's `Stop` stops them, every provider service ends, every
//! credential-store item the app made is deleted, everything that holds a file in the data folder
//! closes and the erase deletes the app's own entries under the data lock. Backups, projects
//! and worktrees stay. An item the store refuses to delete leaves the data
//! folder whole, so the erase can run again. An account that does not sign out stops nothing. One
//! erase runs at a time: a second sent while it runs is refused and starts nothing. The program's
//! `data erase` mode, run with the service stopped, shares the bound on each account's sign-out,
//! the end of each provider's recorded services, the removal of the folders on other volumes and
//! the last steps, the secrets' delete and then the data folder's.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use futures::future::BoxFuture;
use sidekicks_contracts::daemon::data::{
    DaemonDataEraseResponse, DataEraseAccountFailure, DataEraseSignOutFailure, DataExportJobId,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, StorageRemoval};
use sidekicks_provider::account::credential_home::{HomeSignOutError, HomesSignOut};
use sidekicks_provider::account::homes::AccountHomesReadError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, RecordedServicesStop};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::checkpoints::distribution::remove_volume_folder_in;
use sidekicks_session::checkpoints::store::shadows::{
    VolumeFolder, every_volume_folder, owed_folders,
};
use sidekicks_session::checkpoints::volume_folders::VolumeFolderRemoval;
use sidekicks_std::keyed_lock::read_write::KeyWriteHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::credential_store::KeychainRefusal;
use sidekicks_store::credential_store::items::SecretItems;
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::connection::writer_open::DAEMON_DATABASE_FILE_NAME;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use tokio::sync::oneshot;
use tokio::task::JoinError;

use super::export::{ExportJobs, wait_for_export_cleanup};
use crate::daemon::process::DAEMON_STOP_DRAIN_BOUND;
use crate::daemon::wsl::offline::{OfflineRuntimes, remove_installations};

pub(crate) mod mode;
pub(crate) mod storage;

// The two statements the read of the sessions' folders on other volumes prepares.
const VOLUME_FOLDERS_STATEMENTS: usize = 2;

/// A step run by the daemon, failing if shutdown intervenes or the step fails.
pub(crate) type EraseStep<T = ()> =
    Arc<dyn Fn() -> BoxFuture<'static, io::Result<T>> + Send + Sync>;

/// Reports failures signing out or cleaning up each account and any unidentified home.
/// Fails when the homes cannot be read.
pub(crate) type AccountsSignOut =
    Arc<dyn Fn() -> BoxFuture<'static, Result<HomesSignOut, AccountHomesReadError>> + Send + Sync>;

type ResumeSignIns = Box<dyn FnOnce() + Send>;

/// What the erase acts on.
pub(crate) struct DataEraseDeps {
    /// Admission shared with the running service's exports.
    pub(crate) jobs: Arc<Mutex<ExportJobs>>,
    /// The running daemon's distribution channels.
    pub(crate) spawner: Spawner,
    /// The data folder.
    pub(crate) data_folder: RemovalRoot,
    /// The daemon's secrets, whose items the erase checks and deletes.
    pub(crate) secret_items: Arc<SecretItems>,
    /// The registered drivers, each of whose services ends.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// Signs every account home the erase deletes out before it answers, removed and unfinished
    /// ones included, while the services serve, once every sign-in under way has ended.
    pub(crate) sign_out_accounts: AccountsSignOut,
    /// Try the outstanding and live revocations before the reply and gateway shutdown.
    pub(crate) revoke_hosted_account: Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>,
    /// Ends sign-ins and drains account changes, including the startup sweep, before
    /// reading the homes. A timeout refuses this erase and lets accounts resume.
    pub(crate) end_sign_ins:
        Arc<dyn Fn() -> BoxFuture<'static, Option<ResumeSignIns>> + Send + Sync>,
    /// Stops every run and shell and transfers the daemon's exclusive hold to the erase.
    pub(crate) stop_work: EraseStep<DataFolderLock>,
    /// Closes the service's files, leaving the erase in sole possession of the lock.
    pub(crate) close_data_folder: EraseStep,
    /// Ends the process once the erase's reply is written, as the daemon's stop waits for the
    /// reply that asked for it; its caller starts it again.
    pub(crate) end_process: Arc<dyn Fn() + Send + Sync>,
}

/// Why an erase did not start; nothing was erased by this call.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DataEraseRefusal {
    /// An export is still reading the store.
    #[error("an export is running")]
    Exporting(DataExportJobId),
    /// An erase already runs, and erases everything.
    #[error("an erase is already running")]
    Running,
    /// The keychain the erase must empty is locked or cannot be used.
    #[error(transparent)]
    Keychain(#[from] KeychainRefusal),
}

/// Why an erase gave no answer.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DataEraseFailure {
    /// The erase did not start.
    #[error(transparent)]
    Refused(#[from] DataEraseRefusal),
    /// A project, backup or mount could be lost, or ownership could not be checked.
    #[error("service storage could not be erased safely")]
    Storage(#[source] io::Error),
    /// The account inventory was unsafe to take. A later erase may retry.
    #[error("Account changes are still in progress. Try again shortly.")]
    AccountsBusy,
    /// A capture could still publish files. Nothing was removed.
    #[error("File captures are still in progress. Try again shortly.")]
    CapturesBusy(#[source] io::Error),
    /// The erase ended before it answered, as when a provider's sign-out panicked: a failure
    /// inside the service. Sign-ins stay ended until the service restarts, and another erase
    /// start finishes the job.
    #[error(
        "the erase ended before it answered; sign-ins stay ended until the service restarts, and \
         another erase finishes the job"
    )]
    Ended,
}

/// What the erase's last steps left: everything gone, or what stayed and why.
pub(crate) enum DataEraseOutcome {
    /// Every secret and every app-owned entry are gone.
    Erased,
    /// The keychain refused an item, so the data folder stays whole and the erase can run again.
    SecretsKept(KeychainRefusal),
    /// The erase could not safely finish removing these entries.
    FolderNotDeletedWhole(DataFolderLeft),
}

/// The entries of the data folder the erase could not delete, each with its failure.
#[derive(Debug, thiserror::Error)]
#[error("the data folder was not deleted whole (entries left: {})", .entries.len())]
pub(crate) struct DataFolderLeft {
    /// Each entry left, in the order it was tried.
    pub(crate) entries: Vec<DataFolderEntryLeft>,
}

/// One entry of the data folder the erase could not delete; an entry that could not be listed,
/// and the folder itself, are named by the folder.
#[derive(Debug, thiserror::Error)]
#[error("{} was not deleted", .path.display())]
pub(crate) struct DataFolderEntryLeft {
    /// The entry.
    pub(crate) path: PathBuf,
    /// The system's failure.
    #[source]
    pub(crate) source: io::Error,
}

/// Why the sessions' folders on other volumes were not read, so none was removed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum VolumeFoldersReadError {
    /// The database could not be opened or its folders read.
    #[error("the sessions' folders on other volumes could not be read")]
    Read(#[source] Box<dyn Error + Send + Sync>),
    /// The read ended before it answered.
    #[error("the sessions' folders on other volumes were not read")]
    Ended(#[source] JoinError),
}

/// A session's own folder on another volume that the erase left.
#[derive(Debug)]
pub(crate) struct VolumeFolderLeft {
    /// The folder.
    pub(crate) folder: FilesystemPath,
    /// Why its removal failed; `None` when its volume is not connected.
    pub(crate) removal_failure: Option<io::Error>,
}

/// The erase of everything the service keeps.
pub(crate) struct DataErase {
    deps: DataEraseDeps,
    // Keep admission closed even if stopping fails after the caller has its answer.
    captures: OnceLock<KeyWriteHold<'static, PathBuf>>,
}

// Before the erase's answer, cancellation, refusal and unwinding must
// all reopen admission. After that answer the service is shutting down.
struct EraseHold(Option<Arc<Mutex<ExportJobs>>>);

impl EraseHold {
    fn acquire(jobs: &Arc<Mutex<ExportJobs>>) -> Result<Self, DataEraseRefusal> {
        let mut state = lock(jobs);
        if let Some(job) = state.running {
            return Err(DataEraseRefusal::Exporting(job));
        }
        if state.erasing {
            return Err(DataEraseRefusal::Running);
        }
        state.erasing = true;
        Ok(Self(Some(Arc::clone(jobs))))
    }
}

impl Drop for EraseHold {
    fn drop(&mut self) {
        if let Some(jobs) = &self.0 {
            lock(jobs).erasing = false;
        }
    }
}

impl DataErase {
    /// The erase, acting through `deps`.
    pub(crate) fn new(deps: DataEraseDeps) -> Self {
        Self {
            deps,
            captures: OnceLock::new(),
        }
    }

    /// Checks that every credential-store item the erase must delete can be, then starts the erase,
    /// which signs every account out, removes the sessions' folders on other volumes and answers
    /// naming each account failure and each folder left, so the reply is written while the
    /// erase stops the work; a locked store raises its unlock prompt while the person is at the
    /// screen. Fails with [`DataEraseRefusal::Exporting`] while an export reads this store,
    /// with [`DataEraseRefusal::Running`] while an erase runs, and with
    /// [`DataEraseRefusal::Keychain`] when the store is locked or cannot be used; this call then
    /// starts nothing. [`DataEraseFailure::AccountsBusy`] leaves the inventory untouched
    /// when account changes outlast their deadline. [`DataEraseFailure::CapturesBusy`]
    /// leaves captures and sign-ins open for a retry. [`DataEraseFailure::Ended`] means
    /// the erase ended before it answered. A later erase may finish it. Sign-ins
    /// then stay ended until the service restarts. Once started, the erase runs
    /// to its end even if its caller stops waiting for the answer.
    pub(crate) async fn begin(
        self: &Arc<Self>,
    ) -> Result<DaemonDataEraseResponse, DataEraseFailure> {
        let hold = EraseHold::acquire(&self.deps.jobs)?;
        tokio::time::timeout(
            DAEMON_STOP_DRAIN_BOUND,
            wait_for_export_cleanup(&self.deps.data_folder),
        )
        .await
        .map_err(|elapsed| {
            DataEraseFailure::Storage(io::Error::new(io::ErrorKind::TimedOut, elapsed))
        })?;
        self.deps
            .data_folder
            .verify()
            .map_err(DataEraseFailure::Storage)?;
        self.deps
            .secret_items
            .check_for_erase()
            .await
            .map_err(DataEraseRefusal::from)?;
        let (answer, answered) = oneshot::channel();
        let erase = Arc::clone(self);
        tokio::spawn(async move { erase.erase(answer, hold).await });
        answered.await.map_err(|_ended| DataEraseFailure::Ended)?
    }

    // No capture is refused while account changes settle. A capture may start
    // during that wait, so take the definitive hold only after the final check.
    async fn close_admission(&self) -> Result<KeyWriteHold<'static, PathBuf>, DataEraseFailure> {
        let data = &self.deps.data_folder;
        let spawner = &self.deps.spawner;
        tokio::time::timeout(DAEMON_STOP_DRAIN_BOUND, wsl::confirm_writes(spawner, None))
            .await
            .map_err(|elapsed| {
                DataEraseFailure::CapturesBusy(io::Error::new(io::ErrorKind::TimedOut, elapsed))
            })?
            .map_err(DataEraseFailure::CapturesBusy)?;
        data.verify().map_err(DataEraseFailure::Storage)?;
        CaptureHold::if_idle(data.path(), spawner, drop).map_err(DataEraseFailure::CapturesBusy)?;
        let resume = (self.deps.end_sign_ins)()
            .await
            .ok_or(DataEraseFailure::AccountsBusy)?;
        if let Err(error) = data.verify() {
            resume();
            return Err(DataEraseFailure::Storage(error));
        }
        CaptureHold::if_idle(data.path(), spawner, std::convert::identity).map_err(|error| {
            resume();
            DataEraseFailure::CapturesBusy(error)
        })
    }

    fn refuse(
        hold: EraseHold,
        answer: oneshot::Sender<Result<DaemonDataEraseResponse, DataEraseFailure>>,
        failure: DataEraseFailure,
    ) {
        drop(hold);
        if let Err(Err(failure)) = answer.send(Err(failure)) {
            tracing::warn!(
                error = &failure as &dyn Error,
                "the caller left before the erase was refused"
            );
        }
    }

    // Check ownership before sign-out. Once the reply names the accounts and folders left,
    // the service log is the only place to report a failure.
    async fn erase(
        &self,
        answer: oneshot::Sender<Result<DaemonDataEraseResponse, DataEraseFailure>>,
        mut hold: EraseHold,
    ) {
        if let Err(error) = storage::prepare(&self.deps.data_folder).await {
            return Self::refuse(hold, answer, DataEraseFailure::Storage(error));
        }
        let captures = match self.close_admission().await {
            Ok(captures) => captures,
            Err(error) => return Self::refuse(hold, answer, error),
        };
        let mut response = self.sign_out_accounts().await;
        if let Err(error) = self.deps.data_folder.verify() {
            return Self::refuse(hold, answer, DataEraseFailure::Storage(error));
        }
        // Use the live sign-in's latest token, including a rotation that never
        // reached the store. The stop after the reply drains the gateway and account.
        (self.deps.revoke_hosted_account)().await;
        match remove_every_volume_folder(&self.deps.spawner, &self.deps.data_folder).await {
            Ok(left) => {
                response.volume_folders_left = left
                    .into_iter()
                    .map(|left| {
                        if let Some(failure) = &left.removal_failure {
                            tracing::warn!(
                                folder = left.folder.as_str(),
                                error = failure as &(dyn Error + 'static),
                                "a session's folder on another volume was not removed before the \
                                 erase"
                            );
                        }
                        left.folder
                    })
                    .collect();
            }
            Err(failure) => {
                tracing::warn!(
                    error = &failure as &(dyn Error + 'static),
                    "the sessions' folders on other volumes could not be read to remove them \
                     before the erase"
                );
                response.is_volume_folder_list_unread = true;
            }
        }
        if let Err(error) = self.deps.data_folder.verify() {
            return Self::refuse(hold, answer, DataEraseFailure::Storage(error));
        }
        self.captures.get_or_init(|| captures);
        hold.0 = None;
        if answer.send(Ok(response)).is_err() {
            tracing::info!("the erase's caller left before its answer; the erase goes on");
        }
        let lock = match (self.deps.stop_work)().await {
            Ok(lock) => lock,
            Err(error) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "the service could not hand the data folder to the erase"
                );
                (self.deps.end_process)();
                return;
            }
        };
        let deadline = tokio::time::Instant::now() + DAEMON_STOP_DRAIN_BOUND;
        for (_, driver) in self.deps.providers.drivers() {
            driver.shutdown(DaemonStopIntent::Stop, deadline).await;
        }
        // A draining service outlives its driver's stop, so its record ends it.
        let recorded_stops = self.deps.providers.recorded_service_stops();
        let stopped = async {
            let original = self.deps.data_folder.held()?;
            if original.identity()? != lock.root().held()?.identity()? {
                return Err(io::Error::other(
                    "the service handed over a different data folder",
                ));
            }
            stop_every_recorded_service(recorded_stops, lock.root()).await
        }
        .await;
        match stopped {
            Ok(failures) => {
                for failure in failures {
                    tracing::warn!(
                        error = &failure as &(dyn Error + 'static),
                        "a provider's recorded service did not end before the erase"
                    );
                }
            }
            Err(error) => {
                tracing::error!(
                    error = &error as &dyn Error,
                    "the data folder changed before cleanup"
                );
                if let Err(error) = (self.deps.close_data_folder)().await {
                    tracing::warn!(
                        error = &error as &dyn Error,
                        "the service could not close its files"
                    );
                }
                (self.deps.end_process)();
                return;
            }
        }
        let erased = erase_data(
            &self.deps.secret_items,
            lock,
            &self.deps.spawner,
            None,
            || (self.deps.close_data_folder)(),
        )
        .await;
        match erased {
            DataEraseOutcome::Erased => {}
            DataEraseOutcome::SecretsKept(refusal) => tracing::warn!(
                error = &refusal as &(dyn Error + 'static),
                "the secrets could not all be deleted, so the data folder stays and the erase can \
                 run again"
            ),
            DataEraseOutcome::FolderNotDeletedWhole(left) => {
                for entry in &left.entries {
                    tracing::warn!(
                        entry = %entry.path.display(),
                        error = &entry.source as &(dyn Error + 'static),
                        "an entry of the data folder was not deleted"
                    );
                }
            }
        }
        (self.deps.end_process)();
    }

    // Report the sign-out receipt separately from the failure that interrupted cleanup.
    async fn sign_out_accounts(&self) -> DaemonDataEraseResponse {
        match (self.deps.sign_out_accounts)().await {
            Ok(signed_out) => DaemonDataEraseResponse {
                account_failures: signed_out
                    .failures
                    .into_iter()
                    .map(|failure| {
                        tracing::warn!(
                            account = failure.account_id.as_str(),
                            outcome = ?failure.sign_out_outcome,
                            error = &failure.cause as &(dyn Error + 'static),
                            "provider sign-out or cleanup failed during erase"
                        );
                        DataEraseAccountFailure {
                            cause: sign_out_failure(&failure.cause),
                            sign_out_outcome: failure.sign_out_outcome,
                            account_id: failure.account_id,
                            provider: failure.provider,
                            listing: failure.listing,
                        }
                    })
                    .collect(),
                is_account_list_unread: signed_out.has_unnamed_home,
                volume_folders_left: Vec::new(),
                is_volume_folder_list_unread: false,
            },
            Err(failure) => {
                tracing::warn!(
                    error = &failure as &(dyn Error + 'static),
                    "the provider accounts could not be read to sign them out before the erase"
                );
                DaemonDataEraseResponse {
                    account_failures: Vec::new(),
                    is_account_list_unread: true,
                    volume_folders_left: Vec::new(),
                    is_volume_folder_list_unread: false,
                }
            }
        }
    }
}

/// Ends, with `data_folder` the data folder, the lasting services each provider's records name,
/// one provider after another, and answers every failure met; an empty list when all ended.
pub(crate) async fn stop_every_recorded_service(
    stops: impl IntoIterator<Item = RecordedServicesStop>,
    data_folder: &RemovalRoot,
) -> io::Result<Vec<DriverError>> {
    let mut failures = Vec::new();
    for stop in stops {
        data_folder.verify()?;
        if let Err(stopped) = stop(data_folder.path()).await {
            failures.extend(stopped.failures);
        }
    }
    data_folder.verify()?;
    Ok(failures)
}

/// Removes every session's own folder on another volume that the database in `data_folder` names,
/// the folders its purges owe among them, each with its user folder once empty, and answers each
/// folder left: on a volume that is not connected, or whose removal failed, every other folder
/// still tried. Reads nothing when the daemon never made its database. Fails when the folders
/// cannot be read, removing none.
pub(crate) async fn remove_every_volume_folder(
    spawner: &Spawner,
    data_folder: &RemovalRoot,
) -> Result<Vec<VolumeFolderLeft>, VolumeFoldersReadError> {
    let selected = data_folder.clone();
    let folders = tokio::task::spawn_blocking(move || {
        selected.verify()?;
        let folders = read_volume_folders(selected.path())?;
        selected.verify()?;
        Ok::<_, Box<dyn Error + Send + Sync>>(folders)
    })
    .await
    .map_err(VolumeFoldersReadError::Ended)?
    .map_err(VolumeFoldersReadError::Read)?;
    let mut left = Vec::new();
    for folder in folders {
        data_folder
            .verify()
            .map_err(|error| VolumeFoldersReadError::Read(Box::new(error)))?;
        let removal_failure = match remove_volume_folder_in(spawner, &folder).await {
            Ok(VolumeFolderRemoval::Removed) => continue,
            Ok(VolumeFolderRemoval::VolumeAbsent) => None,
            Err(failure) => Some(failure),
        };
        let path = if let Some(sidekicks_contracts::place::Place::Wsl(place)) = &folder.place {
            let guest = wsl::host_path(Some(place), Path::new(folder.folder.as_str()));
            FilesystemPath::new(guest.to_string_lossy().into_owned()).unwrap_or(folder.folder)
        } else {
            folder.folder
        };
        left.push(VolumeFolderLeft {
            folder: path,
            removal_failure,
        });
    }
    Ok(left)
}

/// Reads the session folders and pending removals on other volumes.
pub(super) fn read_volume_folders(
    data_folder: &Path,
) -> Result<Vec<VolumeFolder>, Box<dyn Error + Send + Sync>> {
    let database_path = data_folder.join(DAEMON_DATABASE_FILE_NAME);
    if !database_path.try_exists()? {
        return Ok(Vec::new());
    }
    let connection = open_database_reader(&database_path, VOLUME_FOLDERS_STATEMENTS)?;
    let mut folders = every_volume_folder(&connection)?;
    folders.extend(owed_folders(&connection)?);
    Ok(folders)
}

/// Removes credentials, guest storage and managed files under the same exclusive hold.
/// Reports any item the erase had to leave behind.
pub(crate) async fn erase_data(
    secret_items: &SecretItems,
    lock: DataFolderLock,
    spawner: &Spawner,
    offline: Option<&OfflineRuntimes>,
    close_data_folder: impl FnOnce() -> BoxFuture<'static, io::Result<()>>,
) -> DataEraseOutcome {
    let data_folder = lock.root().path().to_owned();
    let left = |source| DataFolderLeft {
        entries: vec![DataFolderEntryLeft {
            path: data_folder.clone(),
            source,
        }],
    };
    if let Err(error) = lock.root().verify() {
        if let Err(close) = close_data_folder().await {
            tracing::warn!(
                error = &close as &dyn Error,
                "the service could not close its files"
            );
        }
        return DataEraseOutcome::FolderNotDeletedWhole(left(error));
    }
    let secrets = secret_items.erase_all().await;
    let closed = close_data_folder().await;
    if let Err(refusal) = secrets {
        if let Err(error) = closed {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the service also failed to close its files"
            );
        }
        return DataEraseOutcome::SecretsKept(refusal);
    }
    // Keep the installation records and the host mount's target until every guest lets go.
    let prepared = async {
        closed?;
        let selection = storage::after_stop(lock, offline).await?;
        if wsl::is_host(spawner) {
            remove_installations(
                spawner,
                selection.lock.root(),
                &selection.installations,
                StorageRemoval::Erase {
                    folders: &selection.folders,
                    backup_lock: crate::daemon::backup::run::BACKUP_LOCK_FILE_NAME,
                    workspaces:
                        sidekicks_workspace::managed::service::MANAGED_WORKSPACES_FOLDER_NAME,
                },
            )
            .await?;
        }
        Ok::<_, io::Error>(selection)
    }
    .await;
    let selection = match prepared {
        Ok(selection) => selection,
        Err(source) => return DataEraseOutcome::FolderNotDeletedWhole(left(source)),
    };
    // The worker owns the original lock even when its waiter is canceled.
    let deleted = tokio::task::spawn_blocking(move || storage::delete(selection))
        .await
        .unwrap_or_else(|ended| Err(left(io::Error::other(ended))));
    match deleted {
        Ok(()) => DataEraseOutcome::Erased,
        Err(left) => DataEraseOutcome::FolderNotDeletedWhole(left),
    }
}

// Keep a failed final check distinct from a deadline even after confirmed logout.
fn sign_out_failure(failure: &HomeSignOutError) -> DataEraseSignOutFailure {
    match failure {
        HomeSignOutError::NoProvider => DataEraseSignOutFailure::NoProvider,
        HomeSignOutError::Failed(_) => DataEraseSignOutFailure::Failed,
        HomeSignOutError::Overran => DataEraseSignOutFailure::TimedOut,
    }
}

#[cfg(test)]
mod tests;
