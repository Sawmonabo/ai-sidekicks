//! The private folders where providers keep sign-ins and the links to shared agent memory.
//! Signing out keeps the home intact. Separate marks identify homes awaiting registration
//! or kept after removal. Erase all data signs out every home before deleting it.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::hash::BuildHasher;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sidekicks_contracts::daemon::data::DataEraseAccountListing;
use sidekicks_contracts::provider::account::methods::ProviderSignOutOutcome;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, check_mount_path, contains_location,
    create_missing_private_folders, entry_identity, make_folder_link, real_path, wsl,
};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::agent_memory_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

pub use self::identity::{CredentialHomeIdentity, HomePresence};
use self::marks::{MarkedHome, clear_minted_mark};
pub use self::provision::StagedFolder;
pub use self::reset::{CredentialHomeResetError, reset_credential_home};
pub(super) use self::reset::{SignOutOutcome, complete_sign_out};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::homes::{
    AccountHomesReadError, HeldAccountHome, homes_to_erase, query_account_homes,
};
use crate::account::registry::{ProviderAccountRegistry, RegisteredAccount};
use crate::account::resolver::credential_home_folders;
use crate::driver::contract::account::{
    HelperModeAccountLegs, ProviderAccountLegs, ProviderSignOutProgress,
};
use crate::driver::contract::error::DriverError;
use crate::driver::{ProviderAccountFolders, ProviderDescriptor, ProviderDescriptorLookup};

mod identity;
pub mod marks;
mod provision;
mod reset;
#[cfg(any(test, feature = "test-support"))]
pub mod test_legs;

/// The data folder's folder of account homes, one folder per account named by its id.
pub const ACCOUNT_HOMES_FOLDER_NAME: &str = "accounts";

// Concurrent launches must not replace the same memory link at once.
static REPAIR: Mutex<()> = Mutex::new(());

/// The separate bound for each provider logout and each subsequent service withdrawal.
pub const ACCOUNT_SIGN_OUT_BOUND: Duration = Duration::from_secs(30);

/// One account's credential home, always the folder minted for it under the daemon's data folder,
/// an absolute path. Its `Debug` names no path, so a log line that prints it carries none.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialHome(PathBuf, pub(super) Option<CredentialHomeIdentity>);

/// Whether a registered account's home is there to run in: missing, present but holding no
/// sign-in its last observation found, or present and signed in when last observed. Read from the
/// folder and the stored health alone; no credential file is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialHomeCondition {
    /// Nothing stands at the home's path.
    Absent,
    /// A link or a file stands where the home's folder belongs, which is no home to run in.
    NotAFolder,
    /// The folder is there, but its last observation found no usable sign-in, or none was made.
    Husked,
    /// The folder is there and its last observation found it signed in.
    SignedIn,
}

/// Why [`sign_out_homes`] could not complete an account's sign-out or cleanup.
#[derive(Debug, thiserror::Error)]
pub enum HomeSignOutError {
    /// No registered provider runs the account's sign-out.
    #[error("no registered provider signs the account out")]
    NoProvider,
    /// The provider's sign-out or cleanup failed.
    #[error("the provider operation failed")]
    Failed(#[source] DriverError),
    /// A step did not end within its bound.
    #[error("the provider operation timed out")]
    Overran,
}

/// A running erase withdraws account services even when the provider does not answer.
/// An offline erase has only the provider's short-lived command.
#[derive(Clone, Copy)]
pub enum HomeSignOutLegs<'legs> {
    /// Account services owned by the daemon.
    Running(&'legs dyn ProviderAccountLegs),
    /// A command run while the daemon is stopped.
    Offline(&'legs dyn HelperModeAccountLegs),
}

/// One account [`sign_out_homes`] signs out: its id, its provider, how it stood on the list and its
/// home's folders.
pub struct HomeSignOut {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// The account's provider.
    pub provider: ProviderId,
    /// How the account stood on the list.
    pub listing: DataEraseAccountListing,
    pub(super) folders: ProviderAccountFolders,
    pub(super) held: Option<Arc<HeldAccountHome>>,
}

/// One account with a failed sign-out or cleanup step.
#[derive(Debug)]
pub struct HomeSignOutFailure {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// The account's provider.
    pub provider: ProviderId,
    /// How the account stood on the list.
    pub listing: DataEraseAccountListing,
    /// The provider's receipt before the failure.
    pub sign_out_outcome: ProviderSignOutOutcome,
    /// Why the operation failed.
    pub cause: HomeSignOutError,
}

/// What [`sign_out_every_home`] could not complete or identify.
#[derive(Debug)]
pub struct HomesSignOut {
    /// Each failed sign-out or cleanup.
    pub failures: Vec<HomeSignOutFailure>,
    /// Whether a row lacked a valid account or provider id.
    pub has_unnamed_home: bool,
}

// A confirmed logout does not authorize removing a home while its services may still run.
struct HomeRelease {
    signed_out: Result<(), HomeSignOutError>,
    stopped: Result<(), HomeSignOutError>,
}

impl MarkedHome {
    // Only absence under the original accounts folder can settle an unfinished sign-in.
    fn check_parent(&self, data: &Path) -> io::Result<()> {
        let Some(expected) = self.accounts_folder() else {
            return Ok(());
        };
        if expected.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let path = account_homes_folder(data);
        if let Some(held) = &self.cleanup_parent {
            return held.require_identity(&path, expected);
        }
        if DirectoryIdentity::read(&path)? != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    // Keep this handle through withdrawal, removal and the final directory flush.
    fn prepare_cleanup(&mut self, data: &Path) -> io::Result<()> {
        if self.accounts_folder().is_none() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if self.cleanup_parent.is_none() {
            self.cleanup_parent = Some(Arc::new(HeldFolder::open(&account_homes_folder(data))?));
        }
        self.check_parent(data)
    }
}

impl CredentialHome {
    /// The home's folder.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The path and directory evidence from a registration or restore record.
    /// Call [`Self::presence`] before acting on the folder.
    pub fn from_stored(path: PathBuf, identity: Option<CredentialHomeIdentity>) -> Self {
        Self(path, identity)
    }

    /// Bind a test's existing account folders to the same identity as a newly created home.
    #[cfg(any(test, feature = "test-support"))]
    pub fn existing(path: PathBuf, descriptor: Option<&ProviderDescriptor>) -> io::Result<Self> {
        let mut home = Self(path, None);
        home.1 = Some(home.furnished(descriptor)?);
        Ok(home)
    }

    /// A home at `path`, for a driver's test that runs its legs on a folder of its own.
    #[cfg(any(test, feature = "test-support"))]
    pub fn at(path: PathBuf) -> Self {
        Self(path, None)
    }
}

/// The condition of `home`, given the account's stored health state, `None` where it was never
/// observed. Fails with the system's error when the folder cannot be looked at for any reason but
/// its absence.
pub fn classify_credential_home(
    home: &CredentialHome,
    stored_health: Option<ProviderAccountHealthState>,
) -> io::Result<CredentialHomeCondition> {
    match fs::symlink_metadata(home.path()) {
        Ok(metadata) if metadata.is_dir() => Ok(
            if stored_health == Some(ProviderAccountHealthState::Authenticated) {
                CredentialHomeCondition::SignedIn
            } else {
                CredentialHomeCondition::Husked
            },
        ),
        Ok(_) => Ok(CredentialHomeCondition::NotAFolder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(CredentialHomeCondition::Absent)
        }
        Err(error) => Err(error),
    }
}

/// Whether `folder` is an account's home under `data_folder`, by where the homes are made; looks
/// at no folder.
pub fn is_account_home(data_folder: &Path, folder: &Path) -> bool {
    folder.file_name().is_some() && folder.parent() == Some(&*account_homes_folder(data_folder))
}

/// Whether a personal profile reaches private storage through a link or a bind mount.
/// In WSL the Linux and Windows services have separate roots under the same login.
pub async fn is_managed_profile(data: &Path, folder: &Path) -> io::Result<bool> {
    let folder = resolve_real_location(folder).await?;
    let other = wsl::other_data_folder(data);
    for root in [Some(data), other.as_deref()].into_iter().flatten() {
        let root = resolve_real_location(root).await?;
        let selected = folder.clone();
        if tokio::task::spawn_blocking(move || contains_location(&root, &selected)).await?? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An account's home on a disk holding a provider's local files.
pub fn home_path(data_folder: &Path, account_id: &ProviderAccountId) -> PathBuf {
    account_homes_folder(data_folder).join(account_id.as_str())
}

// The folder of account homes under `data_folder`.
fn account_homes_folder(data_folder: &Path) -> PathBuf {
    data_folder.join(ACCOUNT_HOMES_FOLDER_NAME)
}

// The same opaque id is a single name on both the native disk and a mounted copy.
fn account_name(account_id: &ProviderAccountId) -> io::Result<&str> {
    let name = account_id.as_str();
    if sidekicks_platforms::is_regular_write_stage(name)
        || name.contains(['/', '\\', ':', '\0'])
        || name.ends_with(['.', ' '])
        || Path::new(name).file_name() != Some(std::ffi::OsStr::new(name))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid account home name",
        ));
    }
    Ok(name)
}

/// A missing folder can be made later. A link, junction or file is never a managed folder.
pub(super) fn has_folder(path: &Path) -> io::Result<bool> {
    match entry_identity(path).none_if_missing()? {
        None => Ok(false),
        Some(entry) if entry.is_folder => Ok(true),
        Some(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "a managed account folder is a link or a file",
        )),
    }
}

/// Checks the stored path against the account's generated location and rejects redirected
/// account or credential folders, including on the distribution's mounted disk.
pub fn check_managed_home(
    data: &Path,
    id: &ProviderAccountId,
    home: &Path,
    descriptor: Option<&ProviderDescriptor>,
) -> io::Result<bool> {
    account_name(id)?;
    if home.to_str().is_none() || home.as_os_str() != home_path(data, id).as_os_str() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the account home is outside its managed location",
        ));
    }
    let homes = account_homes_folder(data);
    if !has_folder(data)? || !has_folder(&homes)? {
        return Ok(false);
    }
    if !has_folder(home)? {
        let root = real_path(&homes)?;
        check_mount_path(&root, &root)?;
        return Ok(false);
    }
    check_mount_path(&real_path(&homes)?, &real_path(home)?)?;
    if let Some(provider) = descriptor {
        let mut store = home.to_owned();
        for component in provider.account_home_credential_store_folder {
            store.push(component);
            if !has_folder(&store)? {
                break;
            }
            check_mount_path(&real_path(home)?, &real_path(&store)?)?;
        }
    }
    Ok(true)
}

/// Makes `account_id`'s home under `data_folder`, readable by its owner alone from the moment it
/// exists, with the folder of homes above it where that is missing, and the memory link and
/// credential store folder its provider's `descriptor` names in it, none where none is given.
/// Fails with the system's error, `AlreadyExists` when a folder already stands there, which is
/// never taken over. A failed setup that cannot be undone stays marked for recovery.
pub(super) fn create_credential_home(
    data_folder: &Path,
    descriptor: Option<&ProviderDescriptor>,
    account_id: &ProviderAccountId,
    provider: &ProviderId,
    previous: Option<CredentialHomeIdentity>,
) -> io::Result<MarkedHome> {
    account_name(account_id)?;
    if data_folder.to_str().is_none() || !data_folder.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    has_folder(data_folder)?;
    let homes = account_homes_folder(data_folder);
    create_missing_private_folders(&homes)?;
    has_folder(&homes)?;
    let root = real_path(&homes)?;
    check_mount_path(&root, &root)?;
    let home = CredentialHome(home_path(data_folder, account_id), None);
    let (mut marked, held) = MarkedHome::begin(
        data_folder,
        account_id,
        provider,
        home,
        previous,
        descriptor,
    )?;
    let result = marked
        .require_mint(data_folder, descriptor)
        .and_then(|()| link_agent_memory(data_folder, descriptor, marked.home.path()))
        .and_then(|()| marked.finish(data_folder, descriptor));
    if let Err(error) = result {
        let cleanup = if previous.is_some() {
            marked
                .retire_preparation(data_folder, descriptor, &held)
                .map(|()| marked)
        } else {
            marked.retire_unadmitted(data_folder, descriptor, &held)
        };
        drop(held);
        let cleanup = cleanup.and_then(|record| clear_minted_mark(data_folder, &record));
        if let Err(cleanup) = cleanup {
            tracing::warn!(
                error = &cleanup as &(dyn std::error::Error + 'static),
                "a failed home setup remains marked for recovery"
            );
        }
        return Err(error);
    }
    Ok(marked)
}

impl HomeRelease {
    fn into_result(self) -> Result<(), HomeSignOutError> {
        if self.signed_out.is_err()
            && let Err(error) = &self.stopped
        {
            tracing::warn!(
                error = error as &(dyn std::error::Error + 'static),
                "the account's services also failed to stop"
            );
        }
        self.signed_out.and(self.stopped)
    }
}

// The service may hold the old login even if the command timed out or its final
// check failed. An unfinished account also needs withdrawal when its path is gone.
async fn sign_out_and_stop(
    legs: HomeSignOutLegs<'_>,
    account_id: &ProviderAccountId,
    folders: Option<ProviderAccountFolders>,
    deadline: tokio::time::Instant,
    bound: Duration,
    progress: &mut ProviderSignOutProgress,
) -> HomeRelease {
    let signed_out = if let Some(folders) = folders {
        let signing_out = match legs {
            HomeSignOutLegs::Running(legs) => {
                legs.sign_out_home(account_id.clone(), folders, progress)
            }
            HomeSignOutLegs::Offline(legs) => {
                legs.sign_out_home(account_id.clone(), folders, progress)
            }
        };
        match tokio::time::timeout_at(deadline, signing_out).await {
            Ok(Ok(())) => {
                progress.confirmed();
                Ok(())
            }
            Ok(Err(error)) => Err(HomeSignOutError::Failed(error)),
            Err(_elapsed) => Err(HomeSignOutError::Overran),
        }
    } else {
        Ok(())
    };
    let stopped = if let HomeSignOutLegs::Running(legs) = legs {
        match tokio::time::timeout(bound, legs.forget_account(account_id)).await {
            Ok(result) => result.map_err(HomeSignOutError::Failed),
            Err(_elapsed) => Err(HomeSignOutError::Overran),
        }
    } else {
        Ok(())
    };
    HomeRelease {
        signed_out,
        stopped,
    }
}

/// Sign out and remove the unadmitted home only while the original mark and
/// directory still match. `None` for the provider map means no login was started.
/// Return the mark to clear on success. An unavailable provider, unconfirmed logout,
/// failed withdrawal or uncertain identity preserves the mark for recovery.
pub async fn remove_unadmitted_home<S: BuildHasher>(
    data: &Path,
    mut marked: MarkedHome,
    descriptor: Option<&'static ProviderDescriptor>,
    legs: Option<&HashMap<ProviderId, Arc<dyn ProviderAccountLegs>, S>>,
    bound: Duration,
) -> Option<MarkedHome> {
    if marked.replaces().is_some() {
        return None;
    }
    let provider = marked.provider.clone();
    let account = marked.account_id.clone();
    let needs_sign_out = marked.needs_sign_out();
    let root = data.to_owned();
    let held = run_on_blocking_thread(move || {
        marked.prepare_cleanup(&root)?;
        let held = marked.check_minted(&root, descriptor)?;
        marked.check_parent(&root)?;
        Ok((marked, held))
    })
    .await;
    if let Some(available) = legs
        && needs_sign_out
    {
        let Some(legs) = available.get(&provider) else {
            tracing::warn!(
                provider = provider.as_str(),
                "an unfinished sign-in has no sign-out service, so its home stays marked"
            );
            return None;
        };
        // A finished flow can own a temporary folder or a pending observation
        // even if the account path disappeared. Release these by account id
        // independently of whether a path-based sign-out is possible.
        let folders = if let Ok((marked, Some(_))) = &held {
            Some(credential_home_folders(descriptor, &marked.home))
        } else {
            None
        };
        let mut progress = ProviderSignOutProgress::default();
        let release = sign_out_and_stop(
            HomeSignOutLegs::Running(legs.as_ref()),
            &account,
            folders,
            tokio::time::Instant::now() + bound,
            bound,
            &mut progress,
        )
        .await;
        let settled =
            release.stopped.is_ok() && progress.outcome() == ProviderSignOutOutcome::Confirmed;
        if let Err(error) = release.into_result() {
            tracing::warn!(
                provider = provider.as_str(),
                settled,
                error = &error as &(dyn std::error::Error + 'static),
                "an unfinished account's sign-out or cleanup reported a failure"
            );
            if !settled {
                return None;
            }
        }
    }
    let (marked, held) = match held {
        Ok(selected) => selected,
        Err(error) => {
            tracing::warn!(
                provider = provider.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "an unfinished account home could not be verified and stays marked for recovery"
            );
            return None;
        }
    };
    let Some(held) = held else {
        return Some(marked);
    };
    let root = data.to_owned();
    let cleanup =
        run_on_blocking_thread(move || marked.retire_unadmitted(&root, descriptor, &held)).await;
    match cleanup {
        Ok(record) => Some(record),
        Err(error) => {
            tracing::warn!(
                provider = provider.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "a new account's home was not removed; the next start sweeps it"
            );
            None
        }
    }
}

/// Checks the path as the guest sees it, where a link or a bind mount can hide the host's home.
pub(crate) fn check_guest_home(
    data: &Path,
    descriptor: &ProviderDescriptor,
    account: &ProviderAccountId,
) -> io::Result<()> {
    check_managed_home(data, account, &home_path(data, account), Some(descriptor))?;
    Ok(())
}

/// Rechecks the configuration home retained by a session before a settings copy. The current
/// sign-in can belong to another account. A missing home is never recreated by a file watch.
pub fn prepare_setup_home(
    data: &Path,
    mounted_data: Option<&Path>,
    descriptor: &ProviderDescriptor,
    home: &Path,
) -> io::Result<bool> {
    let _hold = sidekicks_std::mutex_lock::lock(&REPAIR);
    let account = home_account(home)?;
    if !check_managed_home(data, &account, home, Some(descriptor))? {
        return Ok(false);
    }
    if let Some(shared) = mounted_data {
        check_guest_home(shared, descriptor, &account)?;
        link_agent_memory(shared, Some(descriptor), home)?;
    }
    Ok(true)
}

/// Parses only the leaf of a home. The path and owner still require a managed home check.
pub fn home_account(home: &Path) -> io::Result<ProviderAccountId> {
    home.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| ProviderAccountId::new(name.to_owned()))
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// A guest publishes its own local folder under the original mint mark. A
/// retry can finish a cut-short publication without adopting a bystander.
/// The credential folder stays on the Windows disk.
pub(crate) fn prepare_guest_home(
    data: &Path,
    shared_data: &Path,
    descriptor: &ProviderDescriptor,
    account: &ProviderAccountId,
    registered: Option<StagedFolder>,
) -> io::Result<(PathBuf, StagedFolder)> {
    let _hold = sidekicks_std::mutex_lock::lock(&REPAIR);
    let path = home_path(data, account);
    check_guest_home(shared_data, descriptor, account)?;
    check_managed_home(data, account, &path, Some(descriptor))?;
    if registered.is_none() {
        let parent = account_homes_folder(data);
        create_missing_private_folders(&parent)?;
        if !has_folder(&parent)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        let root = real_path(&parent)?;
        check_mount_path(&root, &root)?;
    }
    let selected =
        MarkedHome::guest_selection(data, account, &descriptor.provider_id(), registered)?;
    let original = selected.locate(&path)?.ok_or(io::ErrorKind::NotFound)?;
    let held = HeldFolder::open(&original)?;
    if original != path {
        selected.publish(&path, &held)?;
    }
    verify_guest_home(data, account, selected)?;
    held.require_named_entry(&path)?;
    link_agent_memory(shared_data, Some(descriptor), &path)?;
    held.require_named_entry(&path)?;
    Ok((path, selected))
}

/// Retire only the exact guest mint that the native registry has accepted.
pub(crate) fn confirm_guest_home(
    data: &Path,
    account: &ProviderAccountId,
    provider: &ProviderId,
    selected: StagedFolder,
) -> io::Result<()> {
    let _hold = sidekicks_std::mutex_lock::lock(&REPAIR);
    MarkedHome::guest_selection(data, account, provider, Some(selected))?;
    Ok(())
}

/// A missing guest folder cannot authorize pruning a backup. A changed
/// parent, substituted folder or unfinished publication is always refused.
pub fn guest_home_present(
    data: &Path,
    account: &ProviderAccountId,
    selected: StagedFolder,
) -> io::Result<bool> {
    let path = home_path(data, account);
    let present = check_managed_home(data, account, &path, None)?;
    match selected.locate(&path)? {
        None if !present => Ok(false),
        Some(original) if present && original == path => Ok(true),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

/// A live guest selection never authorizes an unpublished or replacement home.
pub(crate) fn verify_guest_home(
    data: &Path,
    account: &ProviderAccountId,
    selected: StagedFolder,
) -> io::Result<()> {
    if !guest_home_present(data, account, selected)? {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(())
}

/// Under an explicit change's home lock, rebuild a missing home or just its
/// separate sign-in directory. A different occupant is always refused. A
/// surviving configuration and its conversations stay in place.
pub(crate) async fn make_missing_credential_home(
    registry: &ProviderAccountRegistry,
    account: &RegisteredAccount,
    hold: &KeyHold<'_, ProviderAccountId>,
) -> Result<CredentialHome, ProviderAccountRegistryError> {
    if hold.key() != &account.account_id {
        return Err(ProviderAccountRegistryError::NotFound);
    }
    let descriptor = registry.provider_descriptor(&account.provider);
    let home = registry.recover_registered_home(account).await?;
    let data = registry.data_folder().to_path_buf();
    let id = account.account_id.clone();
    let provider = account.provider.clone();
    let selected = home.clone();
    let rebuilt = run_on_blocking_thread(move || {
        let previous = selected.identity()?;
        match selected.presence(&data, &id, descriptor)? {
            HomePresence::Missing => {
                create_credential_home(&data, descriptor, &id, &provider, Some(previous)).map(Some)
            }
            HomePresence::ConfigurationOnly => {
                let (mut marked, _held) =
                    MarkedHome::begin(&data, &id, &provider, selected, Some(previous), descriptor)?;
                marked.finish(&data, descriptor)?;
                Ok(Some(marked))
            }
            HomePresence::Complete => Ok(None),
        }
    })
    .await?;
    let Some(rebuilt) = rebuilt else {
        return Ok(home);
    };
    let selected = registry.reconcile_minted_home(&rebuilt).await?;
    let data = registry.data_folder().to_path_buf();
    run_on_blocking_thread(move || {
        if selected != rebuilt.home || !selected.verify(&data, &rebuilt.account_id, descriptor)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(selected)
    })
    .await
    .map_err(Into::into)
}

/// Sign out each selected home in parallel and report failures, including missing providers.
/// Logout and subsequent withdrawal each have their own wait of at most `bound`.
pub async fn sign_out_homes<'legs>(
    accounts: impl IntoIterator<Item = HomeSignOut>,
    lookup: impl Fn(&ProviderId) -> Option<HomeSignOutLegs<'legs>>,
    bound: Duration,
) -> Vec<HomeSignOutFailure> {
    let lookup = &lookup;
    let sign_outs = accounts.into_iter().map(|account| async move {
        let HomeSignOut {
            provider,
            account_id,
            listing,
            held,
            folders,
        } = account;
        let mut progress = ProviderSignOutProgress::default();
        let signing_out = async {
            let deadline = tokio::time::Instant::now() + bound;
            let id = account_id.clone();
            let selection = run_on_blocking_thread(move || {
                let held = held.ok_or(io::ErrorKind::NotFound)?;
                held.verify(&id, &folders)?;
                Ok((held, folders))
            });
            let (_selection, folders) = tokio::time::timeout_at(deadline, selection)
                .await
                .map_err(|_elapsed| HomeSignOutError::Overran)?
                .map_err(|error| {
                    HomeSignOutError::Failed(DriverError::Internal(Box::new(error)))
                })?;
            let legs = lookup(&provider).ok_or(HomeSignOutError::NoProvider)?;
            sign_out_and_stop(
                legs,
                &account_id,
                Some(folders),
                deadline,
                bound,
                &mut progress,
            )
            .await
            .into_result()
        };
        let cause = signing_out.await.err()?;
        Some(HomeSignOutFailure {
            account_id,
            provider,
            listing,
            sign_out_outcome: progress.outcome(),
            cause,
        })
    });
    futures::future::join_all(sign_outs)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Signs every home `Erase all data` deletes out through its provider's legs among `legs`, as
/// [`sign_out_homes`] does, in the folders its provider's descriptor names, found through
/// `find_descriptor`: each listed account's, each whose removal has begun, each removed account's
/// kept home and each home minted for a sign-in that did not finish, read from the accounts table
/// on `reads` and the marks under the daemon's `data_folder`. Reports sign-out and cleanup
/// failures. A row that names no valid account or provider id is skipped, reported in
/// the service log and answered as [`HomesSignOut::has_unnamed_home`], and the rest sign out.
/// Fails when the rows or the marks cannot be read at all, with nothing signed out.
pub async fn sign_out_every_home<S: BuildHasher>(
    reads: &DatabaseReadPool,
    data_folder: &Path,
    find_descriptor: &ProviderDescriptorLookup,
    legs: &HashMap<ProviderId, Arc<dyn ProviderAccountLegs>, S>,
    bound: Duration,
) -> Result<HomesSignOut, AccountHomesReadError> {
    let data_folder = data_folder.to_path_buf();
    let lookup = Arc::clone(find_descriptor);
    let homes = reads
        .read(ReadLength::Short, move |connection| {
            let rows = query_account_homes(connection)?;
            homes_to_erase(rows, &data_folder, &lookup).map_err(AccountHomesReadError::Homes)
        })
        .await?;
    let mut has_unnamed_home = false;
    let mut accounts = Vec::new();
    for home in homes {
        match home.sign_out() {
            Ok(account) => accounts.push(account),
            Err(unnamed) => {
                tracing::warn!(
                    error = &unnamed as &(dyn std::error::Error + 'static),
                    "an account home names no valid id, so its sign-out was skipped"
                );
                has_unnamed_home = true;
            }
        }
    }
    let lookup = |provider: &ProviderId| {
        legs.get(provider)
            .map(|legs| HomeSignOutLegs::Running(legs.as_ref()))
    };
    Ok(HomesSignOut {
        failures: sign_out_homes(accounts, lookup, bound).await,
        has_unnamed_home,
    })
}

impl fmt::Debug for CredentialHome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialHome(..)")
    }
}

/// Checks the managed home's memory link before its process starts. A regular file or folder
/// standing in its place is left untouched and the error reaches the launcher.
pub async fn ensure_agent_memory_link(
    data_folder: &Path,
    descriptor: &'static ProviderDescriptor,
    home: &Path,
) -> Result<(), sidekicks_std::file::BlockingStepError> {
    let data_folder = data_folder.to_owned();
    let home = home.to_owned();
    run_on_blocking_thread(move || {
        let _hold = sidekicks_std::mutex_lock::lock(&REPAIR);
        let account = home_account(&home)?;
        if !check_managed_home(&data_folder, &account, &home, Some(descriptor))? {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        link_agent_memory(&data_folder, Some(descriptor), &home)
    })
    .await
}

// Links the folder its provider's `descriptor` keeps its agents' memory in under `home` to the
// daemon's own agent-memory folder in `data_folder`, made where it is missing; a provider that
// keeps none in its home, or no descriptor, gets no link.
fn link_agent_memory(
    data_folder: &Path,
    descriptor: Option<&ProviderDescriptor>,
    home: &Path,
) -> io::Result<()> {
    let Some(components) = descriptor.and_then(|descriptor| descriptor.account_home_memory_folder)
    else {
        return Ok(());
    };
    let shared = agent_memory_folder(data_folder);
    create_missing_private_folders(&shared)?;
    let link = components
        .iter()
        .fold(home.to_path_buf(), |path, part| path.join(part));
    match fs::read_link(&link) {
        Ok(target) => {
            if target == shared {
                return Ok(());
            }
            match real_path(&link) {
                Ok(actual) if actual == real_path(&shared)? => return Ok(()),
                Ok(_) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || sidekicks_platforms::is_link_loop(&error) => {}
                Err(error) => return Err(error),
            }
            sidekicks_platforms::remove_link(&link)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    make_folder_link(&shared, &link)
}

#[cfg(test)]
pub(crate) mod tests;
