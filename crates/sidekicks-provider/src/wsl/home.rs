//! The local provider home and the sign-in folder the daemon already owns.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::machine::settings::ProviderCommandPathValues;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{self, guest_environment, guest_folders};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::session_place::read_session_place;

use super::command::GuestExecutable;
use super::{Request, user_home};
use crate::account::credential_home::{home_path, prepare_guest_home};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::registry::{ProviderAccountRegistry, RegisteredAccount};
use crate::command_search::ProviderCommandSearch;
use crate::driver::contract::error::DriverError;
use crate::driver::{AccountFoldersError, ProviderDescriptor};
use crate::run::posture::{
    CURATED_CREDENTIAL_POLICY_REF, CredentialDenyPath, CredentialDenyPathKind,
    ExecutionPostureService,
};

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

/// An account and the registry that owns its local homes. The port is only needed on a
/// distribution launch, after the daemon has registered its provider accounts.
pub type GuestAccountRequest<'a> = (
    &'a ProviderAccountId,
    &'a PortRegistration<Arc<ProviderAccountRegistry>>,
);

/// Resolves an existing conversation's account in its original place. This also works during
/// purge, when the worktree may already be gone.
pub async fn session_guest(
    spawner: &Spawner,
    pool: &DatabaseReadPool,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    session_id: SessionId,
    account: GuestAccountRequest<'_>,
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
    account: Option<GuestAccountRequest<'_>>,
) -> Result<Arc<GuestHome>, DriverError> {
    let command = search
        .override_for(&descriptor.provider_id(), Some(&Place::Wsl(place.clone())))
        .await?;
    let account = account
        .map(|(id, registry)| {
            registry
                .require_port()
                .map(|registry| (registry.as_ref(), id))
        })
        .transpose()
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    let mut guest = prepare_home(spawner, place, descriptor, account)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    guest.command = command;
    Ok(Arc::new(guest))
}

/// Resolves a session's local account folders from the daemon's registered account.
pub struct DistributionHomes {
    spawner: Spawner,
    accounts: Arc<PortRegistration<Arc<ProviderAccountRegistry>>>,
}

impl DistributionHomes {
    /// Resolves the daemon's registered accounts when the session starts.
    pub fn new(
        spawner: Spawner,
        accounts: Arc<PortRegistration<Arc<ProviderAccountRegistry>>>,
    ) -> Self {
        Self { spawner, accounts }
    }

    /// Ensures the account home in the session's distribution, recording it only on success.
    /// Fails if that account is gone or the distribution is unavailable.
    pub async fn prepare(
        &self,
        paths: &ProviderCommandPathValues,
        place: WslPlace,
        account_id: ProviderAccountId,
    ) -> Result<GuestHome, AccountFoldersError> {
        let registry = self
            .accounts
            .require_port()
            .map_err(|error| AccountFoldersError::Read(Box::new(error)))?;
        let account = registry.read(account_id).await.map_err(|error| {
            if matches!(error, ProviderAccountRegistryError::NotFound) {
                AccountFoldersError::NotFound
            } else {
                AccountFoldersError::Read(Box::new(error))
            }
        })?;
        let descriptor = registry
            .provider_descriptor(&account.provider)
            .ok_or(AccountFoldersError::NotFound)?;
        let mut home = prepare_registered(&self.spawner, &place, descriptor, registry, &account)
            .await
            .map_err(|error| AccountFoldersError::Read(Box::new(error)))?;
        home.command = crate::installation::command_override(
            paths,
            &account.provider,
            Some(&Place::Wsl(place)),
        )
        .map(|path| path.as_str().to_owned());
        Ok(home)
    }
}

async fn prepare_registered(
    spawner: &Spawner,
    place: &WslPlace,
    descriptor: &ProviderDescriptor,
    registry: &ProviderAccountRegistry,
    account: &RegisteredAccount,
) -> io::Result<GuestHome> {
    let request = Request::Prepare {
        place: place.clone(),
        provider: descriptor.provider_id(),
        account: Some(account.account_id.clone()),
    };
    let home = wsl::request(spawner, place, &request).await?;
    registry
        .record_distribution_home(account, place)
        .await
        .map_err(io::Error::other)?;
    Ok(home)
}

/// The provider's launch paths and base environment in a distribution. Only the mounted
/// sign-in folder is shared between copies of the account home.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestHome {
    /// Set only on the copy returned for a specific resolved executable.
    #[serde(skip)]
    pub(super) selected: Option<GuestExecutable>,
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

/// The storage paths observed when the host selected this distribution. A replacement
/// guest must confirm both before the host uses any paths it retained.
#[derive(Serialize, Deserialize)]
pub struct GuestRoots {
    data: PathBuf,
    mounted_data: PathBuf,
}

impl GuestRoots {
    /// Returns the active roots only if they still name this selected home.
    pub(crate) fn checked(self, spawner: &Spawner) -> io::Result<&wsl::GuestFolders> {
        let folders = guest_folders(spawner)?;
        if self.data.as_os_str() != folders.data.as_os_str()
            || self.mounted_data.as_os_str() != folders.mounted_data.as_os_str()
        {
            return Err(io::Error::other(
                "the distribution's storage folders changed",
            ));
        }
        Ok(folders)
    }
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
    /// The program and file this particular launch resolved, independent of later lookups.
    pub(super) fn selected_program(&self) -> io::Result<GuestExecutable> {
        self.selected.clone().ok_or_else(|| {
            io::Error::other("the distribution's provider program has not been selected")
        })
    }

    /// The original guest roots to verify after a reconnect.
    pub(crate) fn roots(&self) -> GuestRoots {
        GuestRoots {
            data: self.data.clone(),
            mounted_data: self.mounted_data.clone(),
        }
    }

    /// Resolves links in Linux before using a personal profile. The private Windows mount
    /// sits inside the distribution's data folder.
    pub async fn is_managed_profile(&self, spawner: &Spawner, folder: &Path) -> io::Result<bool> {
        let request = Request::IsManagedProfile {
            roots: self.roots(),
            folder: folder.to_owned(),
        };
        wsl::request(spawner, &self.place, &request).await
    }

    /// Checks this distribution's local and mounted account folders before using a shared
    /// sign-in. An unfinished or removed account need not have a local folder or registry row.
    pub async fn check_account_home(
        &self,
        spawner: &Spawner,
        provider: &ProviderDescriptor,
        account: &ProviderAccountId,
    ) -> Result<(), DriverError> {
        let request = Request::CheckAccountHome {
            roots: self.roots(),
            provider: provider.provider_id(),
            account: account.clone(),
        };
        wsl::request::<()>(spawner, &self.place, &request)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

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
    account: Option<(&ProviderAccountRegistry, &ProviderAccountId)>,
) -> io::Result<GuestHome> {
    if let Some((registry, id)) = account {
        let account = registry.read(id.clone()).await.map_err(io::Error::other)?;
        if account.provider != provider.provider_id() {
            return Err(io::ErrorKind::NotFound.into());
        }
        return prepare_registered(spawner, place, provider, registry, &account).await;
    }
    let request = Request::Prepare {
        place: place.clone(),
        provider: provider.provider_id(),
        account: None,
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
        let mounted = home_path(&folders.mounted_data, &id);
        let folders = folders.clone();
        let local = tokio::task::spawn_blocking(move || {
            prepare_guest_home(&folders.data, &folders.mounted_data, provider, &id)
        })
        .await??;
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
        selected: None,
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
