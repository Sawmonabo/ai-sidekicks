//! The home that holds a Claude Code conversation, kept in its binding's recovery data: Claude Code
//! writes a conversation into the configuration home its process runs on, and a switch moves only
//! the sign-in, so after one the conversation stays in a home that is not the account's own, and
//! every later start resumes it there.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::marks::removed_provider;
use sidekicks_provider::account::credential_home::{
    check_managed_home, home_account, home_path, prepare_setup_home,
};
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::{AccountFoldersError, ProviderAccountFolders};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::environment::claude_config_folder;

// The key of a binding's recovery data that names the home holding its conversation.
const CONVERSATION_HOME_KEY: &str = "conversationHome";

/// Reads the recorded location. Only an absent key permits the current account fallback.
/// The service on the disk holding the conversation checks it before use.
pub(crate) fn read_claude_conversation_home(
    runtime_metadata: &Map<String, Value>,
) -> io::Result<Option<PathBuf>> {
    let Some(value) = runtime_metadata.get(CONVERSATION_HOME_KEY) else {
        return Ok(None);
    };
    value
        .as_str()
        .filter(|path| {
            PathRules::NATIVE.names_complete_location(path) || PathRules::Posix.is_absolute(path)
        })
        .map(|path| Some(PathBuf::from(path)))
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// Recheck an account configuration folder on its own disk. A missing folder is a normal
/// purge outcome. No credential folder or memory link is created by a read.
pub(crate) async fn check_local_home(data: &Path, home: &Path) -> io::Result<bool> {
    let data = data.to_owned();
    let home = home.to_owned();
    run_on_blocking_thread(move || prepare_setup_home(&data, None, &DESCRIPTOR, &home))
        .await
        .map_err(io::Error::from)
}

/// A generated configuration home in Linux spelling even when composed on Windows.
pub(crate) fn guest_config_folder(data: &Path, account: &ProviderAccountId) -> PathBuf {
    PathRules::NATIVE
        .posix_form(&home_path(data, account))
        .into()
}

/// Decode only the exact location assigned to a local account in the distribution. Its
/// service checks links and bind mounts under both service roots before use.
pub(crate) fn guest_config_account(data: &Path, folder: &Path) -> io::Result<ProviderAccountId> {
    let account = home_account(folder)?;
    if guest_config_folder(data, &account).as_os_str() != folder.as_os_str() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(account)
}

impl ClaudeSpawnSources {
    /// Check the host registry before a guest is asked to open either of an account's homes.
    /// Only the original configuration may survive removal, never the active sign-in.
    pub(crate) async fn registered_folders(
        &self,
        account: &ProviderAccountId,
    ) -> Result<Option<ProviderAccountFolders>, DriverError> {
        let id = account.clone();
        let record = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, Box<dyn Error + Send + Sync>>(query_registered_account(reader, &id)?)
            })
            .await
            .map_err(DriverError::Internal)?;
        let Some(record) = record else {
            return Ok(None);
        };
        if record.provider != DESCRIPTOR.provider_id() || record.account_id != *account {
            return Err(AccountFoldersError::NotFound.into());
        }
        let folders = credential_home_folders(Some(&DESCRIPTOR), &record.credential_home);
        let data = self.data_folder.clone();
        run_on_blocking_thread(move || {
            check_managed_home(
                &data,
                &record.account_id,
                record.credential_home.path(),
                Some(&DESCRIPTOR),
            )
        })
        .await
        .map_err(internal)?;
        Ok(Some(folders))
    }

    /// A binding can retain another sign-in's configuration, only on its original disk.
    pub(crate) async fn check_conversation_home(
        &self,
        home: &Path,
        guest: Option<&GuestHome>,
    ) -> Result<(), DriverError> {
        let account = if let Some(guest) = guest {
            guest_config_account(&guest.data, home).map_err(internal)?
        } else {
            let account = home_account(home).map_err(internal)?;
            if home_path(&self.data_folder, &account).as_os_str() != home.as_os_str() {
                return Err(AccountFoldersError::CredentialHomeUnavailable.into());
            }
            account
        };
        if self.registered_folders(&account).await?.is_none() {
            let removed = removed_provider(&self.data_folder, &account)
                .await
                .map_err(internal)?;
            if removed != Some(DESCRIPTOR.provider_id()) {
                return Err(AccountFoldersError::NotFound.into());
            }
            check_local_home(&self.data_folder, &home_path(&self.data_folder, &account))
                .await
                .map_err(internal)?;
        }
        if let Some(guest) = guest {
            guest
                .check_account_home(&self.spawner, &DESCRIPTOR, &account)
                .await?;
        }
        Ok(())
    }

    /// An absent recovery location uses the bound account. A malformed account id cannot
    /// borrow another account's home by changing the parent or replacing the path entirely.
    pub(crate) fn bound_home(
        &self,
        account: &ProviderAccountId,
        guest: Option<&GuestHome>,
    ) -> Result<PathBuf, DriverError> {
        let home = match guest {
            Some(guest) => guest_config_folder(&guest.data, account),
            None => home_path(&self.data_folder, account),
        };
        if home_account(&home).map_err(internal)? != *account {
            return Err(AccountFoldersError::CredentialHomeUnavailable.into());
        }
        Ok(home)
    }
}

/// Recovery data naming `home` as the configuration home that holds the conversation.
pub(crate) fn claude_conversation_home_metadata(home: &Path) -> Map<String, Value> {
    Map::from_iter([(
        CONVERSATION_HOME_KEY.to_owned(),
        Value::from(home.to_string_lossy().into_owned()),
    )])
}

/// The path the daemon opens. Process arguments and stored metadata keep the provider spelling.
pub(crate) fn host_config_folder(
    environment: &[(String, String)],
    guest: Option<&GuestHome>,
) -> Option<PathBuf> {
    match guest {
        Some(guest) => claude_config_folder(environment, PathRules::Posix)
            .map(|folder| guest.host_path(&folder)),
        None => claude_config_folder(environment, PathRules::NATIVE),
    }
}

impl ClaudeEndedConversation {
    /// The home in the provider's spelling, before translating any guest path.
    pub(crate) fn config_folder(&self) -> Option<PathBuf> {
        let rules = self
            .guest
            .as_ref()
            .map_or(PathRules::NATIVE, |_| PathRules::Posix);
        claude_config_folder(&self.spawn_environment, rules)
    }

    /// The original process's home as seen by the daemon.
    pub(crate) fn host_config_folder(&self) -> Option<PathBuf> {
        host_config_folder(&self.spawn_environment, self.guest.as_deref())
    }
}

impl ClaudeSpawnBoundLegs {
    /// The spelling of files and environment names in this process.
    pub(crate) fn path_rules(&self) -> PathRules {
        self.guest
            .as_ref()
            .map_or(PathRules::NATIVE, |_| PathRules::Posix)
    }

    /// The process's configuration home in the provider's spelling.
    pub(crate) fn config_folder(&self) -> Option<PathBuf> {
        claude_config_folder(&self.spawn_environment, self.path_rules())
    }

    /// The process's configuration home as seen by the daemon.
    pub(crate) fn host_config_folder(&self) -> Option<PathBuf> {
        host_config_folder(&self.spawn_environment, self.guest.as_deref())
    }

    /// Recovery data naming the configuration home a process started with these legs writes its
    /// conversation into, which every later binding of the conversation keeps; empty where its
    /// environment names none.
    pub(crate) fn conversation_home_record(&self) -> Map<String, Value> {
        self.config_folder()
            .map_or_default(|home| claude_conversation_home_metadata(&home))
    }
}
