//! What the modes of the daemon's own program that act on the data folder with the service stopped
//! share, each failure answered as the mode's outcome: the run on the home folder's data folder,
//! the hold on that folder, the secret items of the person's login session, a keychain that cannot
//! be used, a step that failed before the mode changed anything, and the outcome's one JSON line.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use serde::Serialize;
use sidekicks_contracts::daemon::data::DaemonDataStoreUnavailableDetails;
use sidekicks_contracts::daemon::mode_outcome::DaemonModeOutcome;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_ipc::domain_error::refusal_fields;
use sidekicks_platforms::{
    create_missing_private_folders, create_private_folder, entry_identity, secret_store_offer,
};
use sidekicks_recovery::database_file::restore::check_restore_settled;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::standard_error::write_error_line;
use sidekicks_std::standard_output::write_json_line;
use sidekicks_store::credential_store::KeychainRefusal;
use sidekicks_store::credential_store::items::{SecretItems, SecretItemsStart};
use sidekicks_store::credential_store::os::{
    CredentialStoreAccess, KEYCHAIN_CALL_TIMEOUT, SystemCredentialStore,
};
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::data_folder::lock::{DataFolderLock, DataFolderLockError};

/// The folders a mode acts on: the person's home folder and the data folder in it.
pub(crate) struct ModeFolders {
    /// The person's home folder.
    pub(crate) home_folder: PathBuf,
    /// The daemon's data folder in it.
    pub(crate) data_folder: PathBuf,
}

/// Runs `act` on the home folder and its data folder on a runtime of the mode's own, then writes
/// its outcome on standard output. Exits 0 with a result and 1 with an error, or when the outcome
/// cannot be written, that failure on standard error; `mode` names the mode in a failure.
pub(crate) fn run_data_folder_mode<T: Serialize, Act>(
    mode: &str,
    isolated_home: Option<&Path>,
    act: impl FnOnce(ModeFolders) -> Act,
) -> ExitCode
where
    Act: Future<Output = DaemonModeOutcome<T>>,
{
    let Some(home_folder) = isolated_home
        .map(Path::to_path_buf)
        .or_else(std::env::home_dir)
    else {
        return write_mode_outcome::<T>(
            mode,
            &DaemonModeOutcome::failed(format!("the {mode} found no home folder")),
        );
    };
    let data_folder = data_folder(&home_folder);
    // Refuse before a mode can read settings, create folders or change their permissions.
    if let Err(failure) = sidekicks_platforms::wsl::check_native_storage(&data_folder) {
        return write_mode_outcome::<T>(
            mode,
            &not_started("the data folder is unavailable", &failure),
        );
    }
    let outcome = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(act(ModeFolders {
            home_folder,
            data_folder,
        })),
        Err(failure) => not_started(&format!("the {mode}'s runtime did not start"), &failure),
    };
    write_mode_outcome(mode, &outcome)
}

/// Writes `outcome` on standard output as one JSON line. Exits 0 with a result and 1 with an
/// error, or when the outcome cannot be written, that failure on standard error; `mode` names the
/// mode in that failure.
pub(crate) fn write_mode_outcome<T: Serialize>(
    mode: &str,
    outcome: &DaemonModeOutcome<T>,
) -> ExitCode {
    let exit_code = match outcome {
        DaemonModeOutcome::Result(_) => ExitCode::SUCCESS,
        DaemonModeOutcome::Error(_) => ExitCode::FAILURE,
    };
    if let Err(failure) = write_json_line(outcome) {
        write_error_line(&format!(
            "the {mode}'s outcome could not be written: {}",
            describe_error(&failure)
        ));
        return ExitCode::FAILURE;
    }
    exit_code
}

/// Makes `data_folder` when it is missing and takes its lock. Fails with `daemon.dataFolder.held`
/// while held and with an internal error for a linked folder or an unfinished restore.
pub(crate) async fn hold_data_folder(
    data_folder: &Path,
) -> Result<DataFolderLock, DaemonModeOutcome<()>> {
    let locked_folder = data_folder.to_path_buf();
    tokio::task::spawn_blocking(move || {
        create_missing_private_folders(&locked_folder).map_err(|failure| {
            not_started(
                &format!(
                    "the data folder {} could not be made",
                    locked_folder.display()
                ),
                &failure,
            )
        })?;
        let entry = entry_identity(&locked_folder)
            .map_err(|error| not_started("the data folder could not be checked", &error))?;
        if !entry.is_folder {
            return Err(DaemonModeOutcome::failed(
                "The data folder must be a directory with no link.".to_owned(),
            ));
        }
        create_private_folder(&locked_folder)
            .map_err(|error| not_started("the data folder could not be made private", &error))?;
        let lock = DataFolderLock::take(&locked_folder).map_err(|failure| match failure {
            DataFolderLockError::Held(held) => held.mode_refusal(),
            DataFolderLockError::Lock { .. } | DataFolderLockError::RecordProcessId { .. } => {
                not_started("the data folder could not be held", &failure)
            }
        })?;
        check_restore_settled(&locked_folder)
            .map_err(|error| not_started("the restore has not finished", &error))?;
        Ok(lock)
    })
    .await
    .unwrap_or_else(|ended| {
        Err(not_started(
            "the data folder's lock was not taken",
            &io::Error::other(ended),
        ))
    })
}

/// The locked folder's secrets as the person's login session reaches them.
/// Fails with an internal error when the system gives no random bytes.
pub(crate) fn login_session_secret_items(
    lock: &DataFolderLock,
) -> Result<Arc<SecretItems>, DaemonModeOutcome<()>> {
    mode_secret_items(lock, Arc::new(login_session_store()))
}

/// The login session's store, also available to a check without the folder lock.
pub(crate) fn login_session_store() -> SystemCredentialStore {
    SystemCredentialStore {
        offer: secret_store_offer(),
    }
}

/// Builds the offline mode's secret items with the chosen access for this data folder.
pub(crate) fn mode_secret_items(
    lock: &DataFolderLock,
    access: Arc<dyn CredentialStoreAccess>,
) -> Result<Arc<SecretItems>, DaemonModeOutcome<()>> {
    SecretItems::new(SecretItemsStart {
        data_folder: lock.downgrade(),
        runs_while_logged_out: false,
        access,
        call_timeout: KEYCHAIN_CALL_TIMEOUT,
    })
    .map_err(|failure| not_started("the secrets could not be reached", &failure))
}

/// The refusal of a keychain the mode cannot use: the socket's `daemon.data.storeUnavailable`, with
/// the keychain's cause as its field.
pub(crate) fn store_unavailable(refusal: KeychainRefusal) -> DaemonModeOutcome<()> {
    let message = describe_error(&refusal);
    let (cause, _failure) = refusal.into_cause_and_failure();
    keychain_unavailable(cause, message)
}

/// `daemon.data.storeUnavailable` with `cause` as its field and `message` as its text.
pub(crate) fn keychain_unavailable(
    cause: KeychainRefusalCause,
    message: String,
) -> DaemonModeOutcome<()> {
    let fields: BTreeMap<String, AnyValue> =
        refusal_fields(DaemonDataStoreUnavailableDetails { cause })
            .into_iter()
            .map(|(name, value)| (name, AnyValue(value)))
            .collect();
    DaemonModeOutcome::refused(RefusalCode::DaemonDataStoreUnavailable, message, fields)
}

/// A failure before the mode changed anything, naming the `step` that failed.
pub(crate) fn not_started<T>(step: &str, failure: &(dyn Error + 'static)) -> DaemonModeOutcome<T> {
    DaemonModeOutcome::failed(format!("{step}: {}", describe_error(failure)))
}
