//! The local provider home and the sign-in folder the daemon already owns.

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::machine::settings::ProviderCommandPathValues;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, guest_environment, guest_folders};
use sidekicks_platforms::{Spawner, create_missing_private_folders};

use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::writer::DatabaseWriter;

use super::{Request, user_home};
use crate::account::credential_home::{ensure_memory_link_in_place, home_path};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::registry::record::query_registered_account;
use crate::command_search::ProviderCommandSearch;
use crate::driver::contract::error::DriverError;
use crate::driver::{AccountFoldersError, ProviderDescriptor, ProviderDescriptorLookup};
use crate::run::posture::{
    CURATED_CREDENTIAL_POLICY_REF, CredentialDenyPath, CredentialDenyPathKind,
    ExecutionPostureService,
};
use sidekicks_store::database::session_place::read_session_place;

/// The session's stored distribution without opening it, including during crash recovery.
pub async fn session_distribution(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Option<WslPlace>, DriverError> {
    if !wsl::is_host(spawner) {
        return Ok(None);
    }
    let place = pool
        .read(ReadLength::Short, move |reader| {
            read_session_place(reader, &session_id).map_err(ProviderAccountRegistryError::from)
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    Ok(match place {
        Some(Place::Wsl(place)) => Some(place),
        Some(Place::Windows(_)) | None => None,
    })
}

/// Resolves an existing conversation's account in its original place. This also works during
/// purge, when the worktree may already be gone.
pub async fn session_guest(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    session_id: SessionId,
    account: &ProviderAccountId,
) -> Result<Option<Arc<GuestHome>>, DriverError> {
    let place = session_distribution(spawner, pool, session_id).await?;
    match place {
        Some(place) => account_guest(spawner, search, descriptor, &place, Some(account))
            .await
            .map(Some),
        None => Ok(None),
    }
}

/// Applies a distribution's own command override to an account or a credential-only read.
pub async fn account_guest(
    spawner: &Spawner,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    place: &WslPlace,
    account: Option<&ProviderAccountId>,
) -> Result<Arc<GuestHome>, DriverError> {
    let command = search
        .override_for(&descriptor.provider_id(), Some(&Place::Wsl(place.clone())))
        .await?;
    let mut guest = prepare_home(spawner, place, descriptor, account)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    guest.command = command;
    Ok(Arc::new(guest))
}

/// Resolves a session's local account folders from the daemon's registered account.
pub struct DistributionHomes {
    spawner: Spawner,
    writer: Arc<DatabaseWriter>,
}

impl DistributionHomes {
    /// Uses the daemon's one server per distribution and its one writer.
    pub fn new(spawner: Spawner, writer: Arc<DatabaseWriter>) -> Self {
        Self { spawner, writer }
    }

    /// Ensures the account home in the session's distribution, recording it only on success.
    /// Simultaneous first launches append at most one entry for the distribution.
    pub async fn prepare(
        &self,
        pool: &DatabaseReadPool,
        descriptors: &ProviderDescriptorLookup,
        paths: &ProviderCommandPathValues,
        place: WslPlace,
        account_id: ProviderAccountId,
    ) -> Result<GuestHome, AccountFoldersError> {
        let account = pool
            .read(ReadLength::Short, move |reader| {
                query_registered_account(reader, &account_id)
                    .map_err(|error| AccountFoldersError::Read(Box::new(error)))?
                    .ok_or(AccountFoldersError::NotFound)
            })
            .await?;
        let descriptor =
            descriptors(account.provider.as_str()).ok_or(AccountFoldersError::NotFound)?;
        let mut home = prepare_home(&self.spawner, &place, descriptor, Some(&account.account_id))
            .await
            .map_err(|error| AccountFoldersError::Read(Box::new(error)))?;
        home.command = crate::installation::command_override(
            paths,
            &account.provider,
            Some(&Place::Wsl(place.clone())),
        )
        .map(|path| path.as_str().to_owned());
        if !account.distribution_homes.contains(&place) {
            self.writer
                .write(vec![WriteStatement {
                    sql: Cow::Borrowed(
                        "UPDATE provider_accounts SET distribution_homes = CASE
                     WHEN EXISTS(SELECT 1 FROM json_each(distribution_homes)
                                 WHERE json_extract(value, '$.distro') = @distro)
                     THEN distribution_homes
                     ELSE json_insert(distribution_homes, '$[#]', json_object('distro', @distro))
                     END WHERE account_id = @account AND removal_intent = 0",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@distro", place.distro.as_str()),
                        text_binding("@account", account.account_id.as_str()),
                    ]),
                    expected_row_count: Some(1),
                }])
                .await
                .map_err(|error| AccountFoldersError::Read(Box::new(error)))?;
        }
        Ok(home)
    }
}

/// The provider's launch paths and base environment in a distribution. Only the mounted
/// sign-in folder is shared between copies of the account home.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestHome {
    /// The distribution this launch belongs to.
    pub place: WslPlace,
    /// The distribution user's home.
    pub user_home: PathBuf,
    /// The local data folder on the distribution's disk.
    pub data: PathBuf,
    /// The distribution's override, if set, in its own path spelling.
    pub command: Option<String>,
    /// The scratch folder for processes in this distribution.
    pub scratch: PathBuf,
    /// This distribution's private files and credential locations.
    pub deny_paths: Vec<CredentialDenyPath>,
    /// The provider's Linux managed settings location.
    pub managed_settings: Option<PathBuf>,
    /// The daemon's shared data folder as seen inside this distribution.
    pub mounted_data: PathBuf,
    /// The Linux runtime for commands started by the provider.
    pub daemon_program: PathBuf,
    /// The distribution's own no-op browser command for brokered sign-in.
    pub no_browser_opener: String,
    /// The distribution's login environment before the driver applies its credential policy.
    pub environment: Vec<(String, String)>,
    /// The account's folders for an authenticated launch.
    pub account: Option<GuestAccount>,
}

/// A provider's local configuration and central sign-in, both in the guest's spelling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestAccount {
    /// Configuration and session data on the distribution's disk.
    pub local: PathBuf,
    /// The account on Windows, used only by a credential operation.
    pub mounted: PathBuf,
    /// The provider's sign-in folder in that account.
    pub store: PathBuf,
}

impl fmt::Debug for GuestHome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GuestHome")
            .field("place", &self.place)
            .field("account", &self.account)
            .finish_non_exhaustive()
    }
}

impl GuestHome {
    /// The host spelling of a guest path, for readers which open a file from the daemon.
    pub fn host_path(&self, path: &Path) -> PathBuf {
        wsl::host_path(Some(&self.place), path)
    }

    /// The path to a shared daemon file inside this distribution.
    pub fn mounted_path(&self, data_folder: &Path, file: &Path) -> io::Result<PathBuf> {
        let relative = file.strip_prefix(data_folder).map_err(io::Error::other)?;
        let mut path = self.mounted_data.to_string_lossy().into_owned();
        for component in relative.components() {
            let std::path::Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            path.push('/');
            path.push_str(&name.to_string_lossy());
        }
        Ok(path.into())
    }
}

/// Prepares a distribution's launch folders. It never reads, copies or moves sign-in data.
pub async fn prepare_home(
    spawner: &Spawner,
    place: &WslPlace,
    provider: &ProviderDescriptor,
    account: Option<&ProviderAccountId>,
) -> io::Result<GuestHome> {
    let request = Request::Prepare {
        place: place.clone(),
        provider: provider.provider_id(),
        account: account.cloned(),
    };
    wsl::request(spawner, place, &request).await
}

pub(super) async fn resolve(
    spawner: &Spawner,
    place: WslPlace,
    provider: &'static ProviderDescriptor,
    account: Option<ProviderAccountId>,
) -> io::Result<GuestHome> {
    let environment = guest_environment(spawner)?.snapshot();
    let folders = guest_folders(spawner)?;
    let account = if let Some(id) = account {
        let local = home_path(&folders.data, &id);
        let folder = local.clone();
        tokio::task::spawn_blocking(move || create_missing_private_folders(&folder)).await??;
        ensure_memory_link_in_place(&folders.data, &folders.mounted_data, provider, &local)
            .await
            .map_err(io::Error::other)?;
        let mounted = home_path(&folders.mounted_data, &id);
        let store = provider
            .account_home_credential_store_folder
            .iter()
            .fold(mounted.clone(), |path, part| path.join(part));
        Some(GuestAccount {
            local,
            mounted,
            store,
        })
    } else {
        None
    };
    let user_home = user_home(&environment)?;
    let policy = ExecutionPostureService::protecting(
        user_home,
        CredentialDenyPath {
            path: folders.mounted_data.clone(),
            kind: CredentialDenyPathKind::Folder,
        },
    );
    policy
        .set_private_folders(vec![folders.data.join("private")])
        .expect("a new posture service has no private folders");
    let deny_paths = policy
        .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
        .await
        .map_err(io::Error::other)?
        .deny_paths;
    Ok(GuestHome {
        command: None,
        scratch: crate::scratch_folder::provider_scratch_folder(&folders.data),
        managed_settings: provider.managed_settings_folder(),
        deny_paths,
        place,
        user_home: user_home.to_owned(),
        data: folders.data.clone(),
        mounted_data: folders.mounted_data.clone(),
        daemon_program: std::env::current_exe()?,
        no_browser_opener: sidekicks_platforms::NO_BROWSER_OPENER.to_owned(),
        environment: environment.to_vec(),
        account,
    })
}
