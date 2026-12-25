//! The account homes the app manages, from the accounts table, each provider's switching home
//! under the data folder, and the folders each provider's descriptor names in them: the ones it
//! writes for its own diagnosis, which hold no session's files, so only `Delete old data` removes
//! those, and the ones that hold its conversations, which a backup keeps; and every home an erase
//! signs out before it deletes it, the marked ones beside the listed.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_contracts::daemon::data::DataEraseAccountListing;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{EntryIdentity, HeldFolder, entry_identity};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::text_column;

use crate::account::credential_home::marks::{MarkedHome, read_minted_homes, read_removed_homes};
use crate::account::credential_home::{
    ACCOUNT_HOMES_FOLDER_NAME, CredentialHome, CredentialHomeIdentity, HomeSignOut,
    check_managed_home, has_folder,
};
use crate::account::registry::HomePlacements;
use crate::account::resolver::credential_home_folders;
use crate::driver::registry::ProviderRegistry;
use crate::driver::{ProviderAccountFolders, ProviderDescriptor, ProviderDescriptorLookup};

const ACCOUNT_HOMES_SQL: &str =
    "SELECT account_id, provider, credential_home_path, removal_intent, distribution_homes,
            credential_home_identity
       FROM provider_accounts";

/// Why the account homes could not be read.
#[derive(Debug, thiserror::Error)]
pub enum AccountHomesReadError {
    /// No connection could read.
    #[error("the account homes could not be read")]
    Read(#[from] DatabaseReadError),
    /// The query failed.
    #[error("the account homes could not be queried")]
    Query(#[from] rusqlite::Error),
    /// An account home or one of the marks beside it could not be verified.
    #[error("the account homes and marks could not be verified")]
    Homes(#[source] io::Error),
    /// A row's account id or provider is no valid id, so the folders in its home are not known and
    /// it cannot be signed out.
    #[error("the home of provider account {account_id} names no valid account or provider id")]
    UnnamedHome {
        /// The row's account id.
        account_id: String,
    },
}

/// One account's home and the provider whose account it is.
pub struct AccountHome {
    /// The account's id.
    pub account_id: String,
    /// The provider's id.
    pub provider: String,
    /// The account's home folder.
    pub home: PathBuf,
    identity: Option<CredentialHomeIdentity>,
    /// The distributions with a local copy of this registered account's configuration.
    pub distribution_homes: HomePlacements,
    /// Whether the account's removal has begun.
    pub has_removal_begun: bool,
}

/// One provider's switching home, apart from every account home, where its one switching service
/// keeps the conversations of every session that followed the current account.
pub struct SwitchingHome {
    /// The provider's id.
    pub provider: String,
    /// The home folder.
    pub home: PathBuf,
}

/// One home an erase signs out before it deletes it, and how its account stood on the list.
pub struct HomeToErase {
    home: AccountHome,
    /// How the account stood on the list.
    pub listing: DataEraseAccountListing,
    descriptor: Option<&'static ProviderDescriptor>,
    held: Option<Arc<HeldAccountHome>>,
}

/// The exact folders selected by the inventory, held across provider setup and sign-out.
pub(super) struct HeldAccountHome {
    data: PathBuf,
    descriptor: Option<&'static ProviderDescriptor>,
    home: Arc<HeldFolder>,
    store: Option<HeldFolder>,
}

impl HeldAccountHome {
    fn select(
        data: &Path,
        account: &AccountHome,
        descriptor: Option<&'static ProviderDescriptor>,
        home: Arc<HeldFolder>,
        selected: &mut HashSet<EntryIdentity>,
    ) -> io::Result<Arc<Self>> {
        let folders = account.folders_of(descriptor);
        let store = &folders.credential_store_folder;
        let distinct = store != &folders.configuration_folder;
        let held = Arc::new(Self {
            data: data.to_owned(),
            descriptor,
            home,
            store: (distinct && has_folder(store)?)
                .then(|| HeldFolder::open(store))
                .transpose()?,
        });
        let identity = entry_identity(&account.home)?.identity;
        let (id, _) = account.ids().map_err(io::Error::other)?;
        held.verify(&id, &folders)?;
        if !selected.insert(identity) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(held)
    }

    /// Check both the home and any separate credential folder immediately before dispatch.
    pub(super) fn verify(
        &self,
        id: &ProviderAccountId,
        folders: &ProviderAccountFolders,
    ) -> io::Result<()> {
        let home = &folders.configuration_folder;
        if !check_managed_home(&self.data, id, home, self.descriptor)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        let store = &folders.credential_store_folder;
        if let Some(expected) = folders.identity
            && CredentialHomeIdentity::read(home, store)? != expected
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(held) = &self.store {
            held.require_named_entry(store)?;
        } else if home != store && has_folder(store)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.home.require_named_entry(home)
    }
}

impl AccountHome {
    fn from_mark(mark: &MarkedHome, removed: bool) -> Self {
        Self {
            account_id: mark.account_id.as_str().to_owned(),
            provider: mark.provider.as_str().to_owned(),
            home: mark.home.path().to_path_buf(),
            identity: mark.home.1,
            distribution_homes: mark.distribution_homes.clone(),
            has_removal_begun: removed,
        }
    }

    /// Verifies the location before a provider command or a move of the account's sign-in.
    /// Returns the descriptor that supplied the checked credential folder.
    pub fn check_location(
        &self,
        data: &Path,
        find_descriptor: &ProviderDescriptorLookup,
    ) -> Result<Option<&'static ProviderDescriptor>, AccountHomesReadError> {
        let (descriptor, present) = self.selection(data, find_descriptor)?;
        if !present {
            return Err(AccountHomesReadError::Homes(io::ErrorKind::NotFound.into()));
        }
        Ok(descriptor)
    }

    // Erase also inventories a listed account whose original folder is absent.
    fn selection(
        &self,
        data: &Path,
        find_descriptor: &ProviderDescriptorLookup,
    ) -> Result<(Option<&'static ProviderDescriptor>, bool), AccountHomesReadError> {
        let (id, provider) = self.ids()?;
        let descriptor = find_descriptor(provider.as_str());
        let present = self
            .credential_home()
            .verify(data, &id, descriptor)
            .map_err(AccountHomesReadError::Homes)?;
        Ok((descriptor, present))
    }

    fn ids(&self) -> Result<(ProviderAccountId, ProviderId), AccountHomesReadError> {
        let (Some(id), Some(provider)) = (
            ProviderAccountId::new(self.account_id.clone()),
            ProviderId::new(self.provider.clone()),
        ) else {
            return Err(self.unnamed());
        };
        Ok((id, provider))
    }

    /// The account's folders, by the path rule every provider's account runs on, as its
    /// provider's descriptor, found through `find_descriptor`, names them. Fails with
    /// [`AccountHomesReadError::UnnamedHome`] when the row's provider is no provider id.
    pub fn folders(
        &self,
        find_descriptor: &ProviderDescriptorLookup,
    ) -> Result<ProviderAccountFolders, AccountHomesReadError> {
        let provider = ProviderId::new(self.provider.clone()).ok_or_else(|| self.unnamed())?;
        Ok(self.folders_of(find_descriptor(provider.as_str())))
    }

    // The account's folders as the account of the provider `descriptor` describes.
    fn folders_of(&self, descriptor: Option<&ProviderDescriptor>) -> ProviderAccountFolders {
        credential_home_folders(descriptor, &self.credential_home())
    }

    /// The same original directory selection as an ordinary registered account read.
    pub fn credential_home(&self) -> CredentialHome {
        CredentialHome::from_stored(self.home.clone(), self.identity)
    }

    fn unnamed(&self) -> AccountHomesReadError {
        AccountHomesReadError::UnnamedHome {
            account_id: self.account_id.clone(),
        }
    }
}

/// The switching home under the daemon's `data_folder` of each provider in `providers` whose
/// descriptor names one, whether or not its service ever ran.
pub fn switching_homes(providers: &ProviderRegistry, data_folder: &Path) -> Vec<SwitchingHome> {
    providers
        .drivers()
        .filter_map(|(provider, _)| {
            let folder = providers.descriptor(provider).ok()?.switching_home_folder?;
            Some(SwitchingHome {
                provider: provider.as_str().to_owned(),
                home: data_folder.join(folder),
            })
        })
        .collect()
}

/// Every account home in the accounts table. Fails when the accounts cannot be read.
pub async fn read_account_homes(
    reads: &DatabaseReadPool,
) -> Result<Vec<AccountHome>, AccountHomesReadError> {
    reads.read(ReadLength::Short, query_account_homes).await
}

/// Every account home in the accounts table, read on `connection`, for a caller that holds one read
/// connection of its own with no pool, such as a helper mode. Fails when the query fails.
pub fn query_account_homes(
    connection: &Connection,
) -> Result<Vec<AccountHome>, AccountHomesReadError> {
    let mut statement = connection.prepare_cached(ACCOUNT_HOMES_SQL)?;
    let homes = statement
        .query_map([], |row| {
            let credential_home = CredentialHome::from_row(row, 2, 5)?;
            Ok(AccountHome {
                account_id: row.get(0)?,
                provider: row.get(1)?,
                home: credential_home.path().to_path_buf(),
                identity: credential_home.1,
                has_removal_begun: row.get(3)?,
                distribution_homes: text_column(row, 4, |value| serde_json::from_str(&value))?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(homes)
}

/// An account removed after a switch may still own an active conversation.
/// Include its retained home once, without granting it sign-in authority.
pub fn backup_account_homes(
    data: &Path,
    mut rows: Vec<AccountHome>,
) -> io::Result<Vec<AccountHome>> {
    let registered: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (row.account_id.clone(), index))
        .collect();
    for mark in read_removed_homes(data)? {
        let retained = AccountHome::from_mark(&mark, true);
        if let Some(index) = registered.get(&retained.account_id) {
            let row = &rows[*index];
            if row.provider != retained.provider
                || row.home.as_os_str() != retained.home.as_os_str()
                || row.identity != retained.identity
                || row.distribution_homes != retained.distribution_homes
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
        } else {
            rows.push(retained);
        }
    }
    Ok(rows)
}

impl HomeToErase {
    /// The row used to report a sign-out failure, including an unnamed account.
    pub fn home(&self) -> &AccountHome {
        &self.home
    }

    /// The home's sign-out in the verified folders its provider's descriptor names. Fails with
    /// [`AccountHomesReadError::UnnamedHome`] when the row's account id or provider is no valid id.
    pub fn sign_out(&self) -> Result<HomeSignOut, AccountHomesReadError> {
        let home = &self.home;
        let (account_id, provider) = home.ids()?;
        Ok(HomeSignOut {
            folders: home.folders_of(self.descriptor),
            held: self.held.clone(),
            account_id,
            provider,
            listing: self.listing,
        })
    }
}

/// Every home an erase deletes, from the accounts table's `rows` and the marks under the daemon's
/// `data_folder`: each row, listed or, once its removal has begun, removed; then each removed
/// account's home no row names; then each home minted for a sign-in that did not finish that no
/// row names. One entry per account, a row winning; a marked home whose folder is gone is left
/// out. Fails before any provider runs if a home or sign-in folder is redirected.
pub fn homes_to_erase(
    rows: Vec<AccountHome>,
    data_folder: &Path,
    find_descriptor: &ProviderDescriptorLookup,
) -> io::Result<Vec<HomeToErase>> {
    if has_folder(data_folder)? {
        has_folder(&data_folder.join(ACCOUNT_HOMES_FOLDER_NAME))?;
    }
    let removed = read_removed_homes(data_folder)?;
    let minted = read_minted_homes(data_folder)?;
    let mut named = HashMap::new();
    let mut homes = Vec::with_capacity(rows.len());
    let mut selected = HashSet::new();
    for home in rows {
        let (descriptor, held) = match home.selection(data_folder, find_descriptor) {
            Ok((descriptor, present)) => {
                let held = if present {
                    Some(HeldAccountHome::select(
                        data_folder,
                        &home,
                        descriptor,
                        Arc::new(HeldFolder::open(&home.home)?),
                        &mut selected,
                    )?)
                } else {
                    None
                };
                (descriptor, held)
            }
            // A malformed id is reported as unnamed and never handed to a provider.
            Err(AccountHomesReadError::UnnamedHome { .. }) => (None, None),
            Err(error) => return Err(io::Error::other(error)),
        };
        named.insert(home.account_id.clone(), homes.len());
        homes.push(HomeToErase {
            descriptor,
            held,
            listing: if home.has_removal_begun {
                DataEraseAccountListing::Removed
            } else {
                DataEraseAccountListing::Listed
            },
            home,
        });
    }
    let marked = (removed
        .into_iter()
        .map(|home| (home, DataEraseAccountListing::Removed)))
    .chain(
        minted
            .into_iter()
            .map(|home| (home, DataEraseAccountListing::SignInUnfinished)),
    );
    for (mark, listing) in marked {
        let descriptor = find_descriptor(mark.provider.as_str());
        mark.check_retained(data_folder)?;
        let held = mark.hold(data_folder, descriptor)?;
        if let Some(&index) = named.get(mark.account_id.as_str()) {
            let winner = &homes[index];
            if !mark.needs_sign_out()
                || winner.home.provider != mark.provider.as_str()
                || winner.held.is_some() != held.is_some()
                || winner.home.identity != mark.home.1
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some(selected) = &winner.held {
                selected.verify(&mark.account_id, &winner.home.folders_of(descriptor))?;
            }
            continue;
        }
        let Some(held) = held else {
            continue;
        };
        // A checked preparation may still have only a temporary sibling.
        // The provider cannot have started there.
        if !mark.needs_sign_out() {
            continue;
        }
        let home = AccountHome::from_mark(&mark, listing == DataEraseAccountListing::Removed);
        let held = HeldAccountHome::select(data_folder, &home, descriptor, held, &mut selected)?;
        named.insert(home.account_id.clone(), homes.len());
        homes.push(HomeToErase {
            descriptor,
            home,
            listing,
            held: Some(held),
        });
    }
    Ok(homes)
}

/// The diagnostic folders in a provider's home, on the same disk as the provider.
pub fn account_home_diagnostic_folders(
    descriptor: &ProviderDescriptor,
    home: &Path,
) -> Vec<PathBuf> {
    descriptor_folders(home, descriptor.account_home_diagnostic_folders)
        .map(|(_, folder)| folder)
        .collect()
}

/// The provider's conversation folders and their components under `home`.
pub fn account_home_conversation_folders(
    descriptor: &ProviderDescriptor,
    home: &Path,
) -> Vec<(&'static [&'static str], PathBuf)> {
    descriptor_folders(home, descriptor.account_home_conversation_folders).collect()
}

fn descriptor_folders(
    home: &Path,
    folders: &'static [&'static [&'static str]],
) -> impl Iterator<Item = (&'static [&'static str], PathBuf)> {
    folders.iter().map(move |components| {
        let folder = components
            .iter()
            .fold(home.to_path_buf(), |path, part| path.join(part));
        (*components, folder)
    })
}
