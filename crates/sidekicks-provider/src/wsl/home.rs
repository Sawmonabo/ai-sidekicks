//! The local provider home and the sign-in folder the daemon already owns.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::settings::ProviderCommandPathValues;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{self, guest_environment, guest_folders};
use sidekicks_platforms::{HeldFolder, Spawner, check_mount_path, real_path};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::session_place::read_session_place;

use super::command::GuestExecutable;
use super::read_folder::RegisteredFolder;
use super::{GuestLaunchFolder, Request, user_home};
use crate::account::credential_home::marks::MarkedHome;
use crate::account::credential_home::{
    StagedFolder, check_guest_home, confirm_guest_home, home_path, prepare_guest_home,
    verify_guest_home,
};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::read_folder::ReadFolderSelection;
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
pub async fn account_guest<'a>(
    spawner: &Spawner,
    search: &ProviderCommandSearch,
    descriptor: &ProviderDescriptor,
    target: impl Into<GuestTarget<'a>>,
    account: Option<GuestAccountRequest<'_>>,
) -> Result<Arc<GuestHome>, DriverError> {
    let target = target.into();
    let place = target.place();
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
    let mut guest = prepare_home(spawner, target, descriptor, account)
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
        let mut home = prepare_registered(
            &self.spawner,
            GuestTarget::Current(&place),
            descriptor,
            registry,
            &account,
        )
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
    target: GuestTarget<'_>,
    descriptor: &ProviderDescriptor,
    registry: &ProviderAccountRegistry,
    account: &RegisteredAccount,
) -> io::Result<GuestHome> {
    // Different distributions append to the same account row. Its ordinary
    // sign-in lock may already be held by a caller of this operation.
    static PLACEMENTS: LazyLock<KeyedLock<ProviderAccountId>> = LazyLock::new(KeyedLock::new);
    let id = account.account_id.clone();
    let _hold = PLACEMENTS.acquire(id.clone()).await;
    let place = target.place();
    let current = registry.check_guest_selection(account, place, None).await?;
    let previous = current.distribution_homes.selection(place);
    let home = target
        .prepare(spawner, descriptor, Some((id.clone(), previous)))
        .await?;
    let selected = home.account.as_ref().ok_or(io::ErrorKind::InvalidData)?;
    if selected.selection.0 != id
        || previous.is_some_and(|folder| folder != selected.selection.1)
        || home.place != *place
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let folder = selected.selection.1;
    if previous.is_none() {
        registry
            .record_distribution_home(&current, place, folder)
            .await?;
        let request = Request::ConfirmHome {
            roots: home.roots(),
            provider: current.provider.clone(),
        };
        target.request::<()>(spawner, &request).await?;
    }
    registry
        .check_guest_selection(&current, place, Some(folder))
        .await?;
    Ok(home)
}

/// The provider's launch paths and base environment in a distribution. Only the mounted
/// sign-in folder is shared between copies of the account home.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestHome {
    // A read may keep using this server but may never start a replacement.
    #[serde(skip)]
    running_only: bool,
    /// Set only on the copy returned for a specific resolved executable.
    #[serde(skip)]
    pub(super) selected: Option<GuestExecutable>,
    /// The distribution this launch belongs to.
    pub place: WslPlace,
    /// The distribution user's home.
    pub user_home: PathBuf,
    /// The local data folder on the distribution's disk.
    pub data: PathBuf,
    /// This driver's verified sandbox fallbacks, resolved by this distribution's server.
    pub sandbox_program_folders: Vec<PathBuf>,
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
    // A removed account can constrain a launch but cannot authorize a login or memory import.
    #[serde(skip)]
    retained: Option<RetainedHome>,
}

// A switching conversation has no account-local placement. Its directory must
// still be checked for links and mounts in the distribution's own namespace.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RetainedHome {
    path: PathBuf,
    account: Option<(ProviderAccountId, StagedFolder)>,
}

/// Whether a host operation may start a distribution and which paths it can use.
#[derive(Clone, Copy)]
pub enum GuestTarget<'a> {
    /// A new selection that can start the server.
    Current(&'a WslPlace),
    /// A passive read or update by id through a server already running there.
    Running(&'a WslPlace),
    /// Continue on the original storage roots with the same permission to start the server.
    Selected(&'a GuestHome),
}

impl<'a> From<&'a WslPlace> for GuestTarget<'a> {
    fn from(place: &'a WslPlace) -> Self {
        Self::Current(place)
    }
}

impl<'a> GuestTarget<'a> {
    /// Which distribution may answer this call.
    pub(crate) fn place(self) -> &'a WslPlace {
        match self {
            Self::Current(place) | Self::Running(place) => place,
            Self::Selected(guest) => &guest.place,
        }
    }

    /// The expected roots to check before the guest uses a retained path.
    pub(crate) fn scope(self) -> GuestScope {
        match self {
            Self::Current(_) | Self::Running(_) => GuestScope::Current,
            Self::Selected(guest) => GuestScope::Selected(Box::new(guest.roots())),
        }
    }

    /// Whether an operation must leave the distribution stopped if its channel closes.
    pub fn running_only(self) -> bool {
        match self {
            Self::Current(_) => false,
            Self::Running(_) => true,
            Self::Selected(guest) => guest.running_only,
        }
    }

    /// Never reconnect a passive caller, including after a prior successful request.
    pub(crate) async fn request<T: serde::de::DeserializeOwned>(
        self,
        spawner: &Spawner,
        operation: &impl wsl::Operation,
    ) -> io::Result<T> {
        if self.running_only() {
            wsl::request_if_running(spawner, self.place(), operation)
                .await?
                .ok_or_else(stopped)
        } else {
            wsl::request(spawner, self.place(), operation).await
        }
    }

    /// Keep the same wake policy on streams used by command resolution and launch.
    pub(crate) async fn open(
        self,
        spawner: &Spawner,
        operation: &impl wsl::Operation,
    ) -> io::Result<wsl::WslStream> {
        if self.running_only() {
            wsl::observe(spawner, self.place(), operation)
                .await?
                .ok_or_else(stopped)
        } else {
            wsl::open(spawner, self.place(), operation).await
        }
    }

    async fn prepare(
        self,
        spawner: &Spawner,
        provider: &ProviderDescriptor,
        account: Option<(ProviderAccountId, Option<StagedFolder>)>,
    ) -> io::Result<GuestHome> {
        let request = Request::Prepare {
            place: self.place().clone(),
            scope: self.scope(),
            provider: provider.provider_id(),
            account,
        };
        let mut home: GuestHome = self.request(spawner, &request).await?;
        home.running_only = self.running_only();
        Ok(home)
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "The distribution stopped.")
}

/// Which storage roots may serve a request.
#[derive(Serialize, Deserialize)]
pub enum GuestScope {
    /// Use the running service's own paths.
    Current,
    /// Refuse a server whose storage differs from these previously resolved paths.
    Selected(Box<GuestRoots>),
}

impl GuestScope {
    /// Check before any path-dependent operation, including creating account folders.
    pub(crate) async fn checked(self, spawner: &Spawner) -> io::Result<&wsl::GuestFolders> {
        match self {
            Self::Current => active_folders(spawner).await,
            Self::Selected(roots) => roots.checked(spawner).await,
        }
    }
}

/// The storage paths observed when the host selected this distribution. A replacement
/// guest must confirm both before the host uses any paths it retained.
#[derive(Serialize, Deserialize)]
pub struct GuestRoots {
    data: PathBuf,
    mounted_data: PathBuf,
    account: Option<(ProviderAccountId, StagedFolder)>,
    retained: Option<RetainedHome>,
}

/// Keep the guest's view of the selected directories open while the host checks
/// its original entries and the command waits for the spawner.
pub(super) struct HeldLaunchFolders {
    roots: GuestRoots,
    runtime: wsl::GuestFolders,
    mounted: Option<(&'static ProviderDescriptor, ProviderAccountId)>,
    temporary: Option<GuestLaunchFolder>,
    held: Vec<(PathBuf, HeldFolder)>,
}

impl GuestRoots {
    /// Returns the active roots only if they still name this selected home.
    /// Fails when the selected folders, mount, or account no longer match.
    pub async fn checked(self, spawner: &Spawner) -> io::Result<&wsl::GuestFolders> {
        let folders = guest_folders(spawner)?;
        let selected = folders.clone();
        tokio::task::spawn_blocking(move || self.verify(&selected)).await??;
        Ok(folders)
    }

    /// Bind both roots and each credential or temporary directory before admitting the command.
    pub(super) async fn hold_for_launch(
        self,
        spawner: &Spawner,
        mounted: Option<(&'static ProviderDescriptor, ProviderAccountId)>,
        temporary: Option<GuestLaunchFolder>,
    ) -> io::Result<HeldLaunchFolders> {
        let runtime = guest_folders(spawner)?.clone();
        tokio::task::spawn_blocking(move || {
            let mut folders = HeldLaunchFolders {
                roots: self,
                runtime,
                mounted,
                temporary,
                held: Vec::new(),
            };
            drop(folders.verify()?);
            let mut hold = |path: &Path| -> io::Result<()> {
                let held = HeldFolder::open(path)?;
                held.require_named_entry(path)?;
                folders.held.push((path.to_owned(), held));
                Ok(())
            };
            if let Some((descriptor, account)) = &folders.mounted {
                let home = home_path(&folders.roots.mounted_data, account);
                hold(&home)?;
                let store = mounted_store(&home, descriptor);
                if store != home {
                    hold(&store)?;
                }
            }
            if let Some(GuestLaunchFolder::Directory(path)) = &folders.temporary {
                hold(path)?;
            }
            Ok(folders)
        })
        .await?
    }

    fn verify(&self, runtime: &wsl::GuestFolders) -> io::Result<()> {
        self.require(runtime)?;
        runtime.verify()?;
        let retained = self.retained.as_ref();
        if let Some(home) = retained {
            self.check_folder(&home.path)?;
        }
        let local = retained.and_then(|home| home.account.as_ref());
        for (id, selected) in self.account.iter().chain(local) {
            verify_guest_home(&self.data, id, *selected)?;
        }
        Ok(())
    }

    fn check_folder(&self, path: &Path) -> io::Result<()> {
        if path == self.data || real_path(path)?.as_os_str() != path.as_os_str() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        check_mount_path(&self.data, path)
    }

    /// The account authorized for a write, absent for a personal installation.
    pub(super) fn selected_account(&self) -> io::Result<(ProviderAccountId, StagedFolder)> {
        self.account
            .clone()
            .ok_or_else(|| io::ErrorKind::InvalidInput.into())
    }

    /// Acknowledge only the account this successful guest preparation selected.
    pub(super) async fn confirm(self, spawner: &Spawner, provider: &ProviderId) -> io::Result<()> {
        let (id, selected) = self.selected_account()?;
        let data = self.checked(spawner).await?.data.clone();
        let provider = provider.clone();
        tokio::task::spawn_blocking(move || confirm_guest_home(&data, &id, &provider, selected))
            .await?
    }

    fn matches(&self, data: &Path, mounted_data: &Path) -> bool {
        self.data.as_os_str() == data.as_os_str()
            && self.mounted_data.as_os_str() == mounted_data.as_os_str()
    }

    fn require(&self, folders: &wsl::GuestFolders) -> io::Result<()> {
        if !self.matches(&folders.data, &folders.mounted_data) {
            return Err(io::Error::other(
                "the distribution's storage folders changed",
            ));
        }
        Ok(())
    }
}

impl HeldLaunchFolders {
    /// Check the runtime, registration and held entries. Keep each temporary
    /// folder alive through child exit. Refuse a closed or displaced owner.
    pub(super) fn verify(&self) -> io::Result<Option<Arc<RegisteredFolder>>> {
        self.roots.verify(&self.runtime)?;
        if let Some((provider, account)) = &self.mounted {
            check_account_home(&self.runtime, provider, account)?;
        }
        if let Some(GuestLaunchFolder::Directory(path)) = &self.temporary
            && self
                .roots
                .retained
                .as_ref()
                .is_none_or(|home| home.path != *path)
        {
            self.roots.check_folder(path)?;
        }
        for (path, held) in &self.held {
            held.require_named_entry(path)?;
        }
        if let Some(GuestLaunchFolder::Registered(path)) = &self.temporary {
            if !path.starts_with(&self.roots.data) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            return RegisteredFolder::verify(path).map(Some);
        }
        Ok(None)
    }
}

/// Check both sides of an account operation without requiring a registered local home.
pub(super) fn check_account_home(
    folders: &wsl::GuestFolders,
    provider: &ProviderDescriptor,
    account: &ProviderAccountId,
) -> io::Result<()> {
    for root in [&folders.data, &folders.mounted_data] {
        check_guest_home(root, provider, account)?;
    }
    folders.verify()
}

fn mounted_store(home: &Path, provider: &ProviderDescriptor) -> PathBuf {
    provider
        .account_home_credential_store_folder
        .iter()
        .fold(home.to_owned(), |path, part| path.join(part))
}

// A running server can lose its Windows mount after it first resolved the paths.
async fn active_folders(spawner: &Spawner) -> io::Result<&wsl::GuestFolders> {
    let folders = guest_folders(spawner)?;
    let selected = folders.clone();
    tokio::task::spawn_blocking(move || selected.verify()).await??;
    Ok(folders)
}

/// A provider's local configuration and central sign-in, both in the guest's spelling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestAccount {
    selection: (ProviderAccountId, StagedFolder),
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
    /// Continue on the same roots without permitting a stopped distribution to restart.
    pub fn require_running(&mut self) {
        self.running_only = true;
    }

    /// Restrict this unauthenticated launch to the selected conversation directory.
    /// A local account also needs its original placement. Never create or repair a folder.
    pub fn retain_conversation_home(
        &mut self,
        target: &ReadFolderSelection,
        marked: Option<&MarkedHome>,
    ) -> io::Result<()> {
        if self.account.is_some() || self.retained.is_some() || self.selected.is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.host_path(target.path()) != target.host_path() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let account = if let Some(marked) = marked {
            Some((
                marked.account_id.clone(),
                marked.retained_folder(&self.place)?,
            ))
        } else {
            None
        };
        self.retained = Some(RetainedHome {
            path: target.path().to_owned(),
            account,
        });
        Ok(())
    }

    /// Keep the original configuration beside a different sign-in, or for a
    /// read on an already running guest. Placement never authorizes credentials.
    pub fn retain_account_configuration(
        &mut self,
        owner: ProviderAccountId,
        placement: StagedFolder,
    ) -> io::Result<()> {
        if self
            .account
            .as_ref()
            .map_or(!self.running_only, |payer| payer.selection.0 == owner)
            || self.retained.is_some()
            || self.selected.is_some()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = home_path(&self.data, &owner);
        self.retained = Some(RetainedHome {
            path: sidekicks_platforms::PathRules::NATIVE
                .posix_form(&path)
                .into(),
            account: Some((owner, placement)),
        });
        Ok(())
    }

    /// The program and file this particular launch resolved, independent of later lookups.
    pub(super) fn selected_program(&self) -> io::Result<&GuestExecutable> {
        self.selected.as_ref().ok_or_else(|| {
            io::Error::other("the distribution's provider program has not been selected")
        })
    }

    /// Whether a service already running there can use this selection's paths.
    pub fn shares_storage(&self, other: &Self) -> bool {
        self.place == other.place && self.roots().matches(&other.data, &other.mounted_data)
    }

    /// The original guest roots to verify after a reconnect.
    pub fn roots(&self) -> GuestRoots {
        GuestRoots {
            data: self.data.clone(),
            mounted_data: self.mounted_data.clone(),
            account: self
                .account
                .as_ref()
                .map(|account| account.selection.clone()),
            retained: self.retained.clone(),
        }
    }

    /// Resolves links in Linux before using a personal profile. The private Windows mount
    /// sits inside the distribution's data folder.
    pub async fn is_managed_profile(&self, spawner: &Spawner, folder: &Path) -> io::Result<bool> {
        let request = Request::IsManagedProfile {
            roots: self.roots(),
            folder: folder.to_owned(),
        };
        GuestTarget::Selected(self).request(spawner, &request).await
    }

    /// Checks this distribution's local and mounted account folders before using a shared
    /// sign-in. An unfinished or removed account need not have a local folder or registry row.
    pub async fn check_account_home(
        &self,
        spawner: &Spawner,
        provider: &ProviderDescriptor,
        account: &ProviderAccountId,
    ) -> Result<(), DriverError> {
        GuestTarget::Selected(self)
            .request(spawner, &self.account_home_check(provider, account))
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// Check the original selection through a live channel only. Fail if the channel
    /// has closed, even when the service that selected these roots may start the guest.
    pub async fn check_running_account_home(
        &self,
        spawner: &Spawner,
        provider: &ProviderDescriptor,
        account: &ProviderAccountId,
    ) -> Result<(), DriverError> {
        GuestTarget::Running(&self.place)
            .request(spawner, &self.account_home_check(provider, account))
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    fn account_home_check(
        &self,
        provider: &ProviderDescriptor,
        account: &ProviderAccountId,
    ) -> Request {
        Request::CheckAccountHome {
            roots: self.roots(),
            provider: provider.provider_id(),
            account: account.clone(),
        }
    }

    /// The host spelling of a guest path, for readers which open a file from the daemon.
    pub fn host_path(&self, path: &Path) -> PathBuf {
        wsl::host_path(Some(&self.place), path)
    }

    /// A terminal can belong to a guest even without a hosted session record. Translate
    /// only files staged on this host. Preserve guest paths and local tool references.
    pub fn terminal_attachments(
        &self,
        data_folder: &Path,
        files: &mut [FilesystemPath],
    ) -> io::Result<()> {
        let sessions = sidekicks_store::data_folder::session_storage_root(data_folder);
        for file in files {
            let path = Path::new(file.as_str());
            if path.starts_with(&sessions) {
                let mounted = self.mounted_path(data_folder, path)?;
                *file = FilesystemPath::new(mounted.to_string_lossy().into_owned())
                    .map_err(io::Error::other)?;
            }
        }
        Ok(())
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
pub async fn prepare_home<'a>(
    spawner: &Spawner,
    target: impl Into<GuestTarget<'a>>,
    provider: &ProviderDescriptor,
    account: Option<(&ProviderAccountRegistry, &ProviderAccountId)>,
) -> io::Result<GuestHome> {
    let target = target.into();
    if let Some((registry, id)) = account {
        let account = registry.read(id.clone()).await.map_err(io::Error::other)?;
        if account.provider != provider.provider_id() {
            return Err(io::ErrorKind::NotFound.into());
        }
        return prepare_registered(spawner, target, provider, registry, &account).await;
    }
    target.prepare(spawner, provider, None).await
}

pub(super) async fn resolve(
    spawner: &Spawner,
    place: WslPlace,
    scope: GuestScope,
    provider: &'static ProviderDescriptor,
    account: Option<(ProviderAccountId, Option<StagedFolder>)>,
) -> io::Result<GuestHome> {
    let folders = scope.checked(spawner).await?;
    let environment = guest_environment(spawner)?.snapshot();
    let account = if let Some((id, previous)) = account {
        let mounted = home_path(&folders.mounted_data, &id);
        let folders = folders.clone();
        let account_id = id.clone();
        let (local, selected) = tokio::task::spawn_blocking(move || {
            folders.verify()?;
            let prepared = prepare_guest_home(
                &folders.data,
                &folders.mounted_data,
                provider,
                &id,
                previous,
            )?;
            folders.verify()?;
            Ok::<_, io::Error>(prepared)
        })
        .await??;
        let store = mounted_store(&mounted, provider);
        Some(GuestAccount {
            selection: (account_id, selected),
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
        running_only: false,
        selected: None,
        command: None,
        scratch: crate::scratch_folder::provider_scratch_folder(&folders.data),
        managed_settings: provider.managed_settings_folder(),
        deny_paths,
        place,
        user_home: user_home.to_owned(),
        data: folders.data.clone(),
        sandbox_program_folders: spawner.sandbox_program_folders(provider.command_sandbox_programs),
        mounted_data: folders.mounted_data.clone(),
        daemon_program: std::env::current_exe()?,
        no_browser_opener: sidekicks_platforms::NO_BROWSER_OPENER.to_owned(),
        environment: environment.to_vec(),
        account,
        retained: None,
    })
}
