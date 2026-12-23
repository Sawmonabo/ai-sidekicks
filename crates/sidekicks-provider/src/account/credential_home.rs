//! An account's credential home: the folder the daemon makes for each account under its own data
//! folder, readable by its owner alone, where the provider's own tooling keeps that account's
//! sign-in; whether a registered account's home is there to run in; its reset, the provider's
//! own sign-out followed by the home emptied in place; the sign-out of every home before
//! `Erase all data` deletes them; the sign-out and removal of a home minted for a new account no
//! row took; and the two marks kept beside the homes, outside each: the one a new account carries
//! until a row takes it, and the one a removed account's kept home carries.
//!
//! Where the provider keeps its agents' memory in its home, that folder is a link to the daemon's
//! own agent-memory folder, made with the home and again after each reset, so every account's
//! agents share one memory; the folder the provider keeps the sign-in in is made with them,
//! readable by its owner alone.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::hash::BuildHasher;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use sidekicks_contracts::daemon::data::DataEraseAccountListing;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{
    Spawner, create_missing_private_folders, create_new_private_folder, entry_identity,
    make_folder_link, real_path, remove_tree, wsl,
};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::agent_memory_folder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::account::errors::ProviderAccountRegistryError;
use crate::account::home_lock::AccountHomeLock;
use crate::account::homes::{AccountHomesReadError, homes_to_erase, query_account_homes};
use crate::account::registry::{ProviderAccountRegistry, RegisteredAccount};
use crate::account::resolver::credential_home_folders;
use crate::driver::contract::account::ProviderAccountLegs;
use crate::driver::contract::error::DriverError;
use crate::driver::{ProviderAccountFolders, ProviderDescriptor, ProviderDescriptorLookup};

pub mod marks;
#[cfg(any(test, feature = "test-support"))]
pub mod test_legs;

/// The data folder's folder of account homes, one folder per account named by its id.
pub const ACCOUNT_HOMES_FOLDER_NAME: &str = "accounts";

// Concurrent launches and a reset must not replace the same memory link at once.
static REPAIR: Mutex<()> = Mutex::new(());

/// How long a provider's own sign-out of one account's home may take before the erase, the start's
/// sweep of new accounts' homes or a new account's removal goes on without it.
pub const ACCOUNT_SIGN_OUT_BOUND: Duration = Duration::from_secs(30);

/// One account's credential home, always the folder minted for it under the daemon's data folder,
/// an absolute path. Its `Debug` names no path, so a log line that prints it carries none.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialHome(PathBuf);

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

/// Why a credential home could not be reset.
#[derive(Debug, thiserror::Error)]
pub enum CredentialHomeResetError {
    /// The provider's own sign-out could not run or was refused, so the home was left as it was.
    #[error("the provider's own sign-out did not complete")]
    SignOut(#[source] DriverError),
    /// The account was signed out and its new health recorded, but a home could not be reset.
    #[error("the signed-out account's local home could not be cleared")]
    Cleanup(#[source] ProviderAccountRegistryError),
    /// The account could not be read, its home prepared or its reset stored.
    #[error(transparent)]
    Registry(#[from] ProviderAccountRegistryError),
}

/// Why [`sign_out_homes`] could not sign an account out.
#[derive(Debug, thiserror::Error)]
pub enum HomeSignOutError {
    /// No registered provider runs the account's sign-out.
    #[error("no registered provider signs the account out")]
    NoProvider,
    /// The provider's own sign-out could not run or was refused.
    #[error("the provider's own sign-out did not complete")]
    SignOut(#[source] DriverError),
    /// The sign-out did not end within its bound.
    #[error("the provider's own sign-out outlived its bound")]
    Overran,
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
    /// The account's home's folders, which the sign-out runs in.
    pub folders: ProviderAccountFolders,
}

/// An account [`sign_out_homes`] left signed in: its id, its provider, how it stood on the list,
/// and why.
#[derive(Debug)]
pub struct HomeLeftSignedIn {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// The account's provider.
    pub provider: ProviderId,
    /// How the account stood on the list.
    pub listing: DataEraseAccountListing,
    /// Why it was not signed out.
    pub cause: HomeSignOutError,
}

/// What [`sign_out_every_home`] did: each account it left signed in, with why, and whether a row
/// named no valid account or provider id, so the account list could not all be read.
#[derive(Debug)]
pub struct HomesSignOut {
    /// Each account left signed in, with why.
    pub left_signed_in: Vec<HomeLeftSignedIn>,
    /// Whether a row named no valid account or provider id, so its home was left signed in.
    pub has_unnamed_home: bool,
}

impl CredentialHome {
    /// The home's folder.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The home a registered account's row names.
    pub(super) fn from_stored(path: String) -> Self {
        Self(PathBuf::from(path))
    }

    /// A home at `path`, for a driver's test that runs its legs on a folder of its own.
    #[cfg(any(test, feature = "test-support"))]
    pub fn at(path: PathBuf) -> Self {
        Self(path)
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
    if name.contains(['/', '\\', ':', '\0'])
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
pub(super) fn check_managed_home(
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
    if !has_folder(data)? || !has_folder(&account_homes_folder(data))? || !has_folder(home)? {
        return Ok(false);
    }
    if let Some(provider) = descriptor {
        let mut store = home.to_owned();
        for component in provider.account_home_credential_store_folder {
            store.push(component);
            if !has_folder(&store)? {
                break;
            }
        }
    }
    Ok(true)
}

/// Makes `account_id`'s home under `data_folder`, readable by its owner alone from the moment it
/// exists, with the folder of homes above it where that is missing, and the memory link and
/// credential store folder its provider's `descriptor` names in it, none where none is given.
/// Fails with the system's error, `AlreadyExists` when a folder already stands there, which is
/// never taken over; a home whose contents could not be made is removed again.
pub(super) fn create_credential_home(
    data_folder: &Path,
    descriptor: Option<&ProviderDescriptor>,
    account_id: &ProviderAccountId,
) -> io::Result<CredentialHome> {
    account_name(account_id)?;
    has_folder(data_folder)?;
    let homes = account_homes_folder(data_folder);
    create_missing_private_folders(&homes)?;
    has_folder(&homes)?;
    let home = CredentialHome(home_path(data_folder, account_id));
    create_new_private_folder(home.path())?;
    if let Err(error) = furnish_credential_home(data_folder, descriptor, &home) {
        remove_tree(home.path())?;
        return Err(error);
    }
    Ok(home)
}

/// Signs `home` out through its provider's legs among `legs`, where they are given and the home
/// was made, within `bound`, in the folders its provider's `descriptor` names, then removes it,
/// answering whether it is gone; a home whose sign-out fails or overruns stays.
pub async fn remove_unadmitted_home<S: BuildHasher>(
    account_id: &ProviderAccountId,
    provider: &ProviderId,
    descriptor: Option<&'static ProviderDescriptor>,
    home: &CredentialHome,
    legs: Option<&HashMap<ProviderId, Arc<dyn ProviderAccountLegs>, S>>,
    bound: Duration,
) -> bool {
    let path = home.path().to_owned();
    let id = account_id.clone();
    let check = move || {
        // A mint and a mark both derive this path from the daemon's own data folder.
        let data = path
            .parent()
            .and_then(Path::parent)
            .ok_or(io::ErrorKind::InvalidData)?;
        check_managed_home(data, &id, &path, descriptor)
    };
    let is_made = match run_on_blocking_thread(check.clone()).await {
        Ok(is_made) => is_made,
        Err(error) => {
            tracing::warn!(
                provider = provider.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "a new account's home was not read; the next start sweeps it"
            );
            return false;
        }
    };
    if !is_made {
        return true;
    }
    if let Some(legs) = legs.and_then(|legs| legs.get(provider)) {
        let folders = credential_home_folders(descriptor, home);
        match tokio::time::timeout(bound, legs.sign_out_home(account_id.clone(), folders)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    provider = provider.as_str(),
                    error = &error as &(dyn std::error::Error + 'static),
                    "a new account's home was not signed out; the next start sweeps it"
                );
                return false;
            }
            Err(_elapsed) => {
                tracing::warn!(
                    provider = provider.as_str(),
                    "a new account's sign-out outlived its bound; the next start sweeps its home"
                );
                return false;
            }
        }
    }
    let path = home.path().to_owned();
    match run_on_blocking_thread(move || {
        if check()? {
            sidekicks_platforms::check_no_nested_mounts(&real_path(&path)?)?;
            remove_tree(&path)?;
        }
        Ok(())
    })
    .await
    {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                provider = provider.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "a new account's home was not removed; the next start sweeps it"
            );
            false
        }
    }
}

/// Signs out of the one shared store, then empties the native home and each distribution's
/// local home under the same account lock. A refused sign-out skips cleanup, and a cleanup
/// failure is reported after the other homes and the health record are updated.
pub async fn reset_credential_home(
    registry: &ProviderAccountRegistry,
    home_lock: &AccountHomeLock,
    legs: &dyn ProviderAccountLegs,
    account_id: ProviderAccountId,
    spawner: &Spawner,
) -> Result<CredentialGeneration, CredentialHomeResetError> {
    let hold = home_lock.hold(account_id.clone()).await;
    let account = registry.read(account_id.clone()).await?;
    let folders = make_missing_credential_home(registry, &account, &hold).await?;
    legs.sign_out_home(account_id.clone(), folders)
        .await
        .map_err(CredentialHomeResetError::SignOut)?;

    let descriptor = registry.provider_descriptor(&account.provider);
    let home = account.credential_home;
    let data = registry.data_folder().to_owned();
    let mut cleanup = run_on_blocking_thread(move || {
        empty_home(&data, home.path())?;
        furnish_credential_home(&data, descriptor, &home)
    })
    .await
    .map_err(ProviderAccountRegistryError::from);
    let request = crate::wsl::Request::ResetHome {
        provider: account.provider,
        account: account_id.clone(),
    };
    for place in &account.distribution_homes {
        if let Err(error) = wsl::request::<()>(spawner, place, &request).await {
            tracing::warn!(
                distribution = place.distro.as_str(),
                error = &error as &(dyn std::error::Error + 'static),
                "the signed-out account's local home could not be emptied"
            );
            cleanup = cleanup.and(Err(ProviderAccountRegistryError::CredentialHome(error)));
        }
    }
    let generation = registry
        .record_home_reset(&account_id, &WireInstant::now())
        .await?;
    cleanup.map_err(CredentialHomeResetError::Cleanup)?;
    Ok(generation)
}

/// Empties only the distribution's configuration folder. Its memory link points into the
/// private mount and the credential store there belongs to the native reset.
pub(crate) fn reset_guest_home(
    data: &Path,
    shared_data: &Path,
    descriptor: &ProviderDescriptor,
    account: &ProviderAccountId,
) -> io::Result<()> {
    let _hold = sidekicks_std::mutex_lock::lock(&REPAIR);
    let home = open_guest_home(data, account)?;
    empty_home(data, &home)?;
    link_agent_memory(shared_data, Some(descriptor), &home)
}

/// Checks the path as the guest sees it, where a link or a bind mount can hide the host's home.
pub(crate) fn check_guest_home(
    data: &Path,
    descriptor: &ProviderDescriptor,
    account: &ProviderAccountId,
) -> io::Result<()> {
    check_managed_home(data, account, &home_path(data, account), Some(descriptor))?;
    let homes = account_homes_folder(data);
    if has_folder(&homes)? {
        sidekicks_platforms::check_no_nested_mounts(&real_path(&homes)?)?;
    }
    Ok(())
}

/// Makes a distribution's local home with its shared memory link, without making a second
/// sign-in folder. Fails if an existing folder or link is unsafe to use.
pub(crate) fn prepare_guest_home(
    data: &Path,
    shared_data: &Path,
    descriptor: &ProviderDescriptor,
    account: &ProviderAccountId,
) -> io::Result<PathBuf> {
    let _hold = sidekicks_std::mutex_lock::lock(&REPAIR);
    check_guest_home(shared_data, descriptor, account)?;
    let home = open_guest_home(data, account)?;
    link_agent_memory(shared_data, Some(descriptor), &home)?;
    Ok(home)
}

fn open_guest_home(data: &Path, account: &ProviderAccountId) -> io::Result<PathBuf> {
    account_name(account)?;
    let home = CredentialHome(home_path(data, account));
    make_missing_home(data, &home)?;
    Ok(home.0)
}

fn empty_home(data: &Path, home: &Path) -> io::Result<()> {
    if !is_account_home(data, home)
        || !has_folder(data)?
        || !has_folder(&account_homes_folder(data))?
        || !has_folder(home)?
    {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    sidekicks_platforms::check_no_nested_mounts(&real_path(home)?)?;
    for entry in fs::read_dir(home)? {
        remove_tree(&entry?.path())?;
    }
    Ok(())
}

/// Makes `account`'s home again where it went missing, under its hold on `home_lock` and only
/// while the account is still registered, as its registration made it: readable by its owner
/// alone, with the memory link and the credential store folder its provider names; a home that
/// stands is left as it is. Runs to its end in a task of its own, so a caller that stops waiting
/// never frees the home while its folders are still being made. Answers the home's folders.
/// Fails with [`ProviderAccountRegistryError::NotFound`], making nothing, for an account removed
/// or being removed, with [`ProviderAccountRegistryError::CredentialHome`] when the home cannot be
/// made, or a link or file stands in its place, and with
/// [`ProviderAccountRegistryError::TaskEnded`] when its task ended before it answered.
pub async fn restore_missing_credential_home(
    registry: &Arc<ProviderAccountRegistry>,
    home_lock: &Arc<AccountHomeLock>,
    account: &RegisteredAccount,
) -> Result<ProviderAccountFolders, ProviderAccountRegistryError> {
    let (registry, home_lock) = (Arc::clone(registry), Arc::clone(home_lock));
    let account_id = account.account_id.clone();
    tokio::spawn(async move {
        let hold = home_lock.hold(account_id.clone()).await;
        // Read under the hold, so a removal that took the home first leaves nothing to make.
        let account = registry.read(account_id).await?;
        make_missing_credential_home(&registry, &account, &hold).await
    })
    .await
    .map_err(ProviderAccountRegistryError::TaskEnded)?
}

/// Makes `account`'s home again where it went missing, as its registration made it, under `_hold`,
/// the caller's hold on that home, which it keeps until this answers: readable by its owner alone,
/// with the memory link and the credential store folder its provider names; a home that stands is
/// left as it is. Answers the home's folders. Fails with
/// [`ProviderAccountRegistryError::CredentialHome`] when the home cannot be made, or a link or file
/// stands in its place.
pub(crate) async fn make_missing_credential_home(
    registry: &ProviderAccountRegistry,
    account: &RegisteredAccount,
    _hold: &KeyHold<'_, ProviderAccountId>,
) -> Result<ProviderAccountFolders, ProviderAccountRegistryError> {
    let descriptor = registry.provider_descriptor(&account.provider);
    let data_folder = registry.data_folder().to_path_buf();
    let home = account.credential_home.clone();
    let account_id = account.account_id.clone();
    run_on_blocking_thread(move || {
        check_managed_home(&data_folder, &account_id, home.path(), descriptor)?;
        if make_missing_home(&data_folder, &home)? {
            furnish_credential_home(&data_folder, descriptor, &home)?;
        }
        Ok(())
    })
    .await
    .map_err(ProviderAccountRegistryError::from)?;
    Ok(credential_home_folders(
        descriptor,
        &account.credential_home,
    ))
}

/// Signs every account of `accounts` out in its home through the provider's own sign-out that
/// `sign_out` starts for its provider, all at once and each within `bound`. Answers each account
/// left signed in, with why: [`HomeSignOutError::NoProvider`] where `sign_out` answers `None`.
pub async fn sign_out_homes<'legs>(
    accounts: impl IntoIterator<Item = HomeSignOut>,
    sign_out: impl Fn(
        &ProviderId,
        ProviderAccountId,
        ProviderAccountFolders,
    ) -> Option<BoxFuture<'legs, Result<(), DriverError>>>,
    bound: Duration,
) -> Vec<HomeLeftSignedIn> {
    let sign_outs = accounts.into_iter().map(|account| {
        let signing_out = sign_out(
            &account.provider,
            account.account_id.clone(),
            account.folders,
        );
        async move {
            let cause = match signing_out {
                None => HomeSignOutError::NoProvider,
                Some(signing_out) => match tokio::time::timeout(bound, signing_out).await {
                    Ok(Ok(())) => return None,
                    Ok(Err(error)) => HomeSignOutError::SignOut(error),
                    Err(_elapsed) => HomeSignOutError::Overran,
                },
            };
            Some(HomeLeftSignedIn {
                account_id: account.account_id,
                provider: account.provider,
                listing: account.listing,
                cause,
            })
        }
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
/// on `reads` and the marks under the daemon's `data_folder`. Answers each account it could not
/// sign out, with why. A row that names no valid account or provider id is left signed in, told in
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
                    "an account home names no valid id, so it was left signed in"
                );
                has_unnamed_home = true;
            }
        }
    }
    let sign_out = |provider: &ProviderId, account_id, folders| {
        legs.get(provider)
            .map(|legs| legs.sign_out_home(account_id, folders))
    };
    Ok(HomesSignOut {
        left_signed_in: sign_out_homes(accounts, sign_out, bound).await,
        has_unnamed_home,
    })
}

impl From<CredentialHomeResetError> for HandlerError {
    /// A refused or failed sign-out answers as the driver's error, and a registry failure as the
    /// registry answers it.
    fn from(error: CredentialHomeResetError) -> Self {
        match error {
            CredentialHomeResetError::SignOut(failure) => failure.into(),
            CredentialHomeResetError::Registry(failure)
            | CredentialHomeResetError::Cleanup(failure) => failure.into(),
        }
    }
}

impl fmt::Debug for CredentialHome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CredentialHome(..)")
    }
}

// Makes `home` with the folders above it where it is missing, answering whether it was; a link or
// file standing in its place is refused, never made into a home.
fn make_missing_home(data: &Path, home: &CredentialHome) -> io::Result<bool> {
    has_folder(data)?;
    let homes = account_homes_folder(data);
    create_missing_private_folders(&homes)?;
    if !is_account_home(data, home.path()) || !has_folder(&homes)? {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let is_missing = !has_folder(home.path())?;
    create_missing_private_folders(home.path())?;
    if has_folder(home.path())? {
        Ok(is_missing)
    } else {
        Err(io::ErrorKind::NotADirectory.into())
    }
}

// Makes what an empty `home` holds before any sign-in: the memory link and the folder its
// provider's `descriptor` keeps the account's sign-in in, readable by its owner alone.
fn furnish_credential_home(
    data_folder: &Path,
    descriptor: Option<&ProviderDescriptor>,
    home: &CredentialHome,
) -> io::Result<()> {
    link_agent_memory(data_folder, descriptor, home.path())?;
    create_missing_private_folders(
        &credential_home_folders(descriptor, home).credential_store_folder,
    )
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
        if !is_account_home(&data_folder, &home)
            || !has_folder(&data_folder)?
            || !has_folder(&account_homes_folder(&data_folder))?
            || !has_folder(&home)?
        {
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
