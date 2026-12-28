//! The exact directory entries a service or command must keep through dispatch.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::account::read_folder::{ReadFolder, ReadFolderSelection};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::wsl::{self, GuestHome};
use sidekicks_std::file::run_on_blocking_thread;
use tokio_util::sync::CancellationToken;

use crate::privacy::LaunchSettings;
use crate::service::home::{CodexHomes, PersonalHome};
use crate::service::registry::CodexHomeResolver;
use crate::service::registry::account_home_read::RemovedHome;
use crate::service::supervisor::CodexService;

/// The login that supplied the native service's personal settings before dispatch.
pub(crate) struct PersonalLaunchCheck {
    homes: Option<Arc<CodexHomes>>,
    settings: Option<(Arc<CodexService>, LaunchSettings)>,
    selected: PathBuf,
}

/// The directories selected for an account command, independent of their path spelling.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum LaunchFolders {
    /// A sign-in or registered home, with a separate database when mounted in a guest.
    Account(Arc<ProviderAccountFolders>, Option<ReadFolderSelection>),
    /// The shared conversation directory. Its payer can change without moving the home.
    Switching(ReadFolderSelection),
    /// A temporary home on the same disk as the process.
    Read(ReadFolderSelection),
    /// A private sign-in on a host mount and the temporary database on the guest disk.
    MountedSignIn(ReadFolderSelection, ReadFolderSelection),
    /// A retained conversation home with no login or cleanup authority.
    Removed(RemovedHome),
}

/// The service's directory selection and existing withdrawal signal, carried to the spawner.
#[derive(Clone)]
pub(crate) struct ServiceLaunchCheck {
    /// Original entries selected before executable resolution.
    pub(crate) folders: LaunchFolders,
    /// The owner's signal that no further launch may start.
    pub(crate) withdrawing: CancellationToken,
    /// A command may also be bound to a particular account registration.
    pub(crate) admission: Option<Arc<CancellationToken>>,
}

impl PersonalLaunchCheck {
    /// A fixed selection, including a distribution's login, never follows the host login.
    pub(in crate::service) fn native(source: &PersonalHome, selected: PathBuf) -> Option<Self> {
        let PersonalHome::Native(homes) = source else {
            return None;
        };
        Some(Self {
            homes: Some(Arc::clone(homes)),
            settings: None,
            selected,
        })
    }

    /// A managed launch rechecks its original choices after any spawner queue wait.
    pub(in crate::service) fn for_service(
        service: &Arc<CodexService>,
        settings: &LaunchSettings,
        selected: PathBuf,
    ) -> Self {
        Self {
            homes: match &service.dependencies().personal_home {
                PersonalHome::Native(homes) => Some(Arc::clone(homes)),
                PersonalHome::Selected(_) => None,
            },
            settings: Some((Arc::clone(service), settings.clone())),
            selected,
        }
    }

    /// A checked job can yield the spawner while the selected disk answers.
    pub(super) fn take_settings(&mut self) -> Option<BoxFuture<'static, io::Result<()>>> {
        let (service, settings) = self.settings.take()?;
        Some(Box::pin(async move {
            settings.verify(&service).await.map_err(io::Error::other)
        }))
    }

    /// Refuse a login change while this launch waited on the log or the native spawner.
    pub(super) fn verify(&self) -> io::Result<()> {
        if let Some(homes) = &self.homes
            && homes.terminal_reach_home().codex_home.as_os_str() != self.selected.as_os_str()
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    }
}

impl ServiceLaunchCheck {
    /// Either the owner or the original registration can withdraw this command.
    pub(crate) fn is_withdrawn(&self) -> bool {
        self.withdrawing.is_cancelled()
            || self
                .admission
                .as_ref()
                .is_some_and(|admission| admission.is_cancelled())
    }
}

impl LaunchFolders {
    /// Carry the original account identities across service starts and command retries.
    pub(in crate::service) fn registered(folders: ProviderAccountFolders) -> Self {
        Self::Account(Arc::new(folders), None)
    }

    /// Keep the exact selection made by the caller, including any temporary database.
    pub(crate) fn account(folders: &ProviderAccountFolders, sqlite: Option<&ReadFolder>) -> Self {
        Self::Account(Arc::new(folders.clone()), sqlite.map(ReadFolder::selection))
    }

    /// Only a private read or database can confirm exit through its directory owner.
    pub(in crate::service) fn private_read(&self) -> Option<&ReadFolderSelection> {
        match self {
            Self::Account(_, sqlite) => sqlite.as_ref(),
            Self::Read(home) | Self::MountedSignIn(_, home) => Some(home),
            Self::Switching(_) | Self::Removed(_) => None,
        }
    }

    /// Pin a mounted login or a selected directory through the guest's actual spawn.
    pub(super) fn guest_check(&self) -> wsl::GuestLaunchCheck<'_> {
        let account = match self {
            Self::Account(folders, Some(_)) => Some((&crate::DESCRIPTOR, folders.as_ref())),
            Self::Account(_, None)
            | Self::Read(_)
            | Self::MountedSignIn(..)
            | Self::Switching(_)
            | Self::Removed(_) => None,
        };
        let temporary = match self {
            Self::Switching(home) => Some(home),
            Self::Removed(home) => Some(home.target()),
            Self::Account(_, _) | Self::Read(_) | Self::MountedSignIn(..) => self.private_read(),
        };
        wsl::GuestLaunchCheck {
            account,
            temporary,
            progress: None,
        }
    }

    /// Check the original entries on the thread about to launch the process.
    pub(crate) fn verify_entry(&self) -> io::Result<()> {
        match self {
            Self::Account(folders, sqlite) => {
                folders.verify_entry()?;
                if let Some(sqlite) = sqlite {
                    sqlite.verify_entry()?;
                }
                Ok(())
            }
            Self::MountedSignIn(home, sqlite) => {
                home.verify_entry()?;
                sqlite.verify_entry()
            }
            Self::Read(home) | Self::Switching(home) => home.verify_entry(),
            Self::Removed(home) => home.verify_entry(),
        }
    }

    /// Check each entry on its original disk. Refuse lost guest ownership or changed folders.
    pub(crate) async fn verify(&self) -> io::Result<()> {
        match self {
            Self::Account(folders, sqlite) => {
                if let Some(sqlite) = sqlite {
                    sqlite.verify().await?;
                }
                folders.verify().await.map_err(io::Error::from)
            }
            Self::MountedSignIn(home, sqlite) => {
                sqlite.verify().await?;
                home.verify().await
            }
            Self::Read(home) | Self::Switching(home) => home.verify().await,
            Self::Removed(home) => {
                home.verify_guest().await?;
                let home = home.clone();
                run_on_blocking_thread(move || home.verify_entry())
                    .await
                    .map_err(io::Error::from)
            }
        }
    }

    /// Check the guest's view of a mounted account before the host's final identity check.
    pub(crate) async fn verify_guest(
        &self,
        spawner: &Spawner,
        guest: &GuestHome,
        account: &ProviderAccountId,
    ) -> io::Result<()> {
        guest
            .check_account_home(spawner, &crate::DESCRIPTOR, account)
            .await
            .map_err(io::Error::other)?;
        self.verify().await
    }
}
