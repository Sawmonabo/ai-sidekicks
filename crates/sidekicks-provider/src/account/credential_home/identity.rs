//! The registered home and the separate credential folder, where a provider uses one.
//! Only creation establishes ownership. A later occupant of either path cannot inherit it.

use std::io;
use std::path::Path;

use rusqlite::Row;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::DirectoryIdentity;
use sidekicks_std::file::{BlockingStepError, run_on_blocking_thread};
use sidekicks_store::database::stored_column::optional_text_column;

use super::{CredentialHome, check_managed_home, has_folder};
use crate::account::resolver::credential_home_folders;
use crate::driver::{ProviderAccountFolders, ProviderDescriptor};

/// Persistent identities of the account's own directories. No credential file is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CredentialHomeIdentity {
    pub(super) home: DirectoryIdentity,
    pub(super) store: Option<DirectoryIdentity>,
}

/// Which parts of the original account are still on disk. A replaced entry is an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomePresence {
    /// The configuration folder is gone.
    Missing,
    /// Only the configuration folder remains. The provider uses a separate store.
    ConfigurationOnly,
    /// All the provider's original folders are present.
    Complete,
}

impl CredentialHomeIdentity {
    /// Identify the folders just created for an account. Refuse a disk where a
    /// reused directory number could not be distinguished at the next start.
    pub fn read(configuration: &Path, store: &Path) -> io::Result<Self> {
        let home = DirectoryIdentity::read(configuration)?;
        let store = (configuration != store)
            .then(|| DirectoryIdentity::read(store))
            .transpose()?;
        if home.is_ambiguous() || store.is_some_and(DirectoryIdentity::is_ambiguous) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(Self { home, store })
    }

    /// The registered configuration folder, which owns conversation storage.
    pub fn configuration(&self) -> DirectoryIdentity {
        self.home
    }

    /// The same bounded record is used on admission, home replacement and restore.
    pub fn to_stored(self) -> io::Result<String> {
        serde_json::to_string(&self).map_err(io::Error::other)
    }
}

impl CredentialHome {
    /// Read the path and its directory evidence from the same row.
    pub(in crate::account) fn from_row(
        row: &Row<'_>,
        path: usize,
        identity: usize,
    ) -> rusqlite::Result<Self> {
        Ok(Self::from_stored(
            row.get::<_, String>(path)?.into(),
            optional_text_column(row, identity, |text| serde_json::from_str(&text))?,
        ))
    }

    /// Read the identities of a freshly furnished home and its credential store.
    pub(super) fn furnished(
        &self,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<CredentialHomeIdentity> {
        let folders = credential_home_folders(descriptor, self);
        CredentialHomeIdentity::read(self.path(), &folders.credential_store_folder)
    }

    /// The identity selected by registration. A row without one authorizes no folder.
    pub fn identity(&self) -> io::Result<CredentialHomeIdentity> {
        self.1.ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    /// The distinct credential folder, for providers that use one.
    pub(super) fn separate_store(
        &self,
        descriptor: Option<&ProviderDescriptor>,
    ) -> Option<std::path::PathBuf> {
        let folders = credential_home_folders(descriptor, self);
        (folders.configuration_folder != folders.credential_store_folder)
            .then_some(folders.credential_store_folder)
    }

    /// Authenticate surviving folders even when another one has disappeared.
    pub fn presence(
        &self,
        data: &Path,
        account: &ProviderAccountId,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<HomePresence> {
        if !check_managed_home(data, account, self.path(), descriptor)? {
            return Ok(HomePresence::Missing);
        }
        let expected = self.identity()?;
        if let Some(store) = self.separate_store(descriptor)
            && !has_folder(&store)?
        {
            if expected.store.is_none()
                || expected.home.is_ambiguous()
                || DirectoryIdentity::read(self.path())? != expected.home
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(HomePresence::ConfigurationOnly);
        }
        if expected != self.furnished(descriptor)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(HomePresence::Complete)
    }

    /// Only a complete pair may be used by the provider. Missing folders can be
    /// recreated only by the owner of an explicit account change.
    pub fn verify(
        &self,
        data: &Path,
        account: &ProviderAccountId,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<bool> {
        Ok(self.presence(data, account, descriptor)? == HomePresence::Complete)
    }
}

impl ProviderAccountFolders {
    /// The two folders a provider fixture owns, identified at creation like a real account.
    #[cfg(any(test, feature = "test-support"))]
    pub fn existing(configuration: &Path, store: &Path) -> io::Result<Self> {
        Ok(Self {
            identity: Some(CredentialHomeIdentity::read(configuration, store)?),
            configuration_folder: configuration.to_owned(),
            credential_store_folder: store.to_owned(),
        })
    }

    /// Check the original selection again after an asynchronous lookup and before
    /// handing the credential store to a provider. Refuse missing and replaced folders.
    pub async fn verify(&self) -> Result<(), BlockingStepError> {
        let folders = self.clone();
        run_on_blocking_thread(move || folders.verify_entry()).await
    }

    /// Check both original folders on the thread about to launch the provider.
    /// Blocks on disk and fails if either entry is missing or has changed.
    pub fn verify_entry(&self) -> io::Result<()> {
        let selected = self.identity.ok_or(io::ErrorKind::InvalidData)?;
        let current = CredentialHomeIdentity::read(
            &self.configuration_folder,
            &self.credential_store_folder,
        )?;
        if current != selected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}
