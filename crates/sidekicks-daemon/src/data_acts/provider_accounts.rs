//! The provider accounts a mode acts on with the service stopped: their homes, read on a database
//! connection of the mode's own, the homes an erase deletes, and the bundle their providers'
//! helper-mode legs read.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{LoginEnvironment, Spawner, entry_identity, wsl};
use sidekicks_provider::account::homes::{
    AccountHome, HomeToErase, homes_to_erase, query_account_homes,
};
use sidekicks_provider::command_search::ProviderCommandSearch;
use sidekicks_provider::driver::HelperModeServices;
use sidekicks_provider::installation::preferred_distribution;
use sidekicks_provider::scratch_folder::provider_scratch_folder;
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::connection::writer_open::{DAEMON_DATABASE_FILE_NAME, has_schema};
use tokio::runtime::Handle;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

use crate::daemon::process::start::options::ProviderBaseEnvironment;
use crate::data_acts::mode_outcome::ModeFolders;
use crate::provider_table::{PROVIDERS, table_descriptor_lookup};

// The one statement the read of the account homes prepares.
const ACCOUNT_HOMES_STATEMENTS: usize = 1;

/// Why a mode could not reach the provider accounts or what their legs read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ModeAccountsError {
    /// The accounts table, or the marks kept beside the homes, could not be read.
    #[error("the provider accounts could not be read")]
    Read(#[source] Box<dyn Error + Send + Sync>),
    /// The read ended before it answered.
    #[error("the provider accounts were not read")]
    ReadEnded(#[source] JoinError),
    /// The thread the providers' processes start on did not start.
    #[error("the providers' spawner did not start")]
    Spawner(#[source] io::Error),
    /// The distributions available for offline sign-out could not be listed.
    #[error("the providers' distributions could not be listed")]
    Distributions(#[source] io::Error),
    /// The login shell's environment could not be read.
    #[error("the providers' environment could not be read")]
    Environment(#[source] io::Error),
}

/// Every account home the accounts table in `data_folder` lists, read on a connection of the
/// mode's own; none when the daemon never made its database. Fails when the table cannot be read.
pub(crate) async fn read_account_homes(
    data_folder: &Path,
) -> Result<Vec<AccountHome>, ModeAccountsError> {
    let data = data_folder.to_owned();
    tokio::task::spawn_blocking(move || {
        let rows = load_account_homes(&data)?;
        let lookup = table_descriptor_lookup();
        for row in &rows {
            row.check_location(&data, &lookup)
                .map_err(io::Error::other)?;
        }
        Ok::<_, io::Error>(rows)
    })
    .await
    .map_err(ModeAccountsError::ReadEnded)?
    .map_err(|error| ModeAccountsError::Read(Box::new(error)))
}

/// Every home an erase of `data_folder` deletes, as [`homes_to_erase`] reads them: the rows the
/// accounts table lists, none when the daemon never made its database, and the marked homes, read
/// either way. Fails when the table or the marks cannot be read.
pub(crate) async fn read_homes_to_erase(
    data_folder: &Path,
) -> Result<Vec<HomeToErase>, ModeAccountsError> {
    let data_folder = data_folder.to_path_buf();
    tokio::task::spawn_blocking(move || load_homes_to_erase(&data_folder))
        .await
        .map_err(ModeAccountsError::ReadEnded)?
        .map_err(|error| ModeAccountsError::Read(Box::new(error)))
}

/// Checks the same rows, marks and folders the erase will use, before it ends any sign-in.
pub(crate) fn validate_account_homes(data: &Path) -> io::Result<()> {
    load_homes_to_erase(data).map(drop)
}

fn load_homes_to_erase(data: &Path) -> io::Result<Vec<HomeToErase>> {
    homes_to_erase(load_account_homes(data)?, data, &table_descriptor_lookup())
}

fn load_account_homes(data: &Path) -> io::Result<Vec<AccountHome>> {
    let Some(connection) = open_account_database(data)? else {
        return Ok(Vec::new());
    };
    query_account_homes(&connection).map_err(io::Error::other)
}

/// Read the current registrations under the data lock, including unfinished removals.
/// A database that was never created has no registrations.
pub(crate) fn open_account_database(data: &Path) -> io::Result<Option<rusqlite::Connection>> {
    let Some(folder) = entry_identity(data).none_if_missing()? else {
        return Ok(None);
    };
    if !folder.is_folder {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let database = data.join(DAEMON_DATABASE_FILE_NAME);
    let Some(entry) = entry_identity(&database).none_if_missing()? else {
        return Ok(None);
    };
    if !entry.metadata.is_file() {
        return Err(io::Error::other(
            "the accounts database is a link or a special file",
        ));
    }
    let connection =
        open_database_reader(&database, ACCOUNT_HOMES_STATEMENTS).map_err(io::Error::other)?;
    if !has_schema(&connection).map_err(io::Error::other)? {
        return Ok(None);
    }
    Ok(Some(connection))
}

/// What the providers' helper-mode legs read: a spawner of their own on the mode's runtime, the
/// folders, the base environment every provider process starts from, captured from the login
/// shell as a start captures it, and the names every provider sets, so each process on an account
/// home starts as a session's on that home does. Fails when the spawner does not start or the
/// environment cannot be read.
pub(crate) async fn helper_mode_services(
    folders: &ModeFolders,
) -> Result<HelperModeServices, ModeAccountsError> {
    let spawner = Spawner::new(Handle::current()).map_err(ModeAccountsError::Spawner)?;
    helper_mode_services_with_spawner(folders, spawner).await
}

/// Resolves provider commands using the mode's own spawner and distribution servers.
/// Fails if the login environment or provider installations cannot be read.
pub(crate) async fn helper_mode_services_with_spawner(
    folders: &ModeFolders,
    spawner: Spawner,
) -> Result<HelperModeServices, ModeAccountsError> {
    let (login, search) = ProviderBaseEnvironment::Capture
        .start(
            &spawner,
            &folders.home_folder,
            &folders.data_folder,
            &CancellationToken::new(),
        )
        .await
        .map_err(ModeAccountsError::Environment)?;
    helper_services(folders, spawner, LoginEnvironment::new(&login), search).await
}

/// Build provider helper legs with the login capture from the current service start.
/// Fail as the offline helper's installation lookup does.
pub(crate) async fn helper_services_with_login(
    folders: &ModeFolders,
    spawner: Spawner,
    login: LoginEnvironment,
) -> Result<HelperModeServices, ModeAccountsError> {
    let search = ProviderCommandSearch::new(spawner.clone(), folders.data_folder.clone())
        .with_native_paths(login.clone());
    helper_services(folders, spawner, login, search).await
}

async fn helper_services(
    folders: &ModeFolders,
    spawner: Spawner,
    login: LoginEnvironment,
    search: ProviderCommandSearch,
) -> Result<HelperModeServices, ModeAccountsError> {
    let settings = Arc::new(
        crate::daemon::machine_settings::file::MachineSettingsFile::new(
            crate::daemon::machine_settings::file::machine_settings_file_path(&folders.home_folder),
        ),
    );
    Ok(HelperModeServices {
        account_distributions: account_distributions(folders, &spawner).await?,
        command_search: Arc::new(search.with_settings(settings)),
        spawner,
        data_folder: folders.data_folder.clone(),
        provider_scratch_folder: provider_scratch_folder(&folders.data_folder),
        home_folder: folders.home_folder.clone(),
        base_environment: login,
        reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(PROVIDERS)),
    })
}

// One installation lookup for the whole erase, including homes kept after removal.
async fn account_distributions(
    folders: &ModeFolders,
    spawner: &Spawner,
) -> Result<HashMap<ProviderId, WslPlace>, ModeAccountsError> {
    if !wsl::is_host(spawner) {
        return Ok(HashMap::new());
    }
    let distributions = wsl::distributions(spawner)
        .await
        .map_err(ModeAccountsError::Distributions)?;
    let database = folders.data_folder.join(DAEMON_DATABASE_FILE_NAME);
    tokio::task::spawn_blocking(move || {
        let mut places = HashMap::new();
        if !distributions.is_empty() && database.try_exists()? {
            let reader = open_database_reader(&database, 1)?;
            for descriptor in PROVIDERS {
                let provider = descriptor.provider_id();
                if let Some(place) = preferred_distribution(&reader, &provider, &distributions)? {
                    places.insert(provider, place);
                }
            }
        }
        Ok::<_, Box<dyn Error + Send + Sync>>(places)
    })
    .await
    .map_err(ModeAccountsError::ReadEnded)?
    .map_err(ModeAccountsError::Read)
}
