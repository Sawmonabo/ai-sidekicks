//! Codex's config read and the machine probe on the person's own Codex folder. Each runs on the
//! daemon's service there where one fits; otherwise on a transient service on the folder, never
//! the folder's service, which stops once the last read on it settles: config reads and probes
//! share the one running there while any of them holds it, as reads on an account's home do, so
//! sessions created at once start one process. A transient service unloads a conversation as its
//! connection drops, so a probe that follows a config read runs on the service the read started.
//! The probe never runs on a joined service, whose unload delay the daemon does not set, so its
//! throwaway conversation would outlive it. A stored turn is read only where the folder's own
//! service failed a wait's reads or answers nothing, so always on a transient service. Where the
//! person has no Codex folder, a config read or a probe runs on the transient service shared on an
//! empty folder of the daemon's own, made for the first of them and removed once that service
//! stopped, so the read makes no folder of theirs while Codex's system and managed layers still
//! apply.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_platforms::{
    DirectoryIdentity, PathRules, check_no_nested_mounts, create_new_private_folder,
    entry_identity, real_path, remove_tree,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::check_personal_folder;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::account_home_read::{HeldServiceOnHome, HomeHold};
use crate::service::registry::transient::TRANSIENT_HOLDS;
use crate::service::registry::{CodexServiceRegistry, is_terminal_reach_home, personal_folder};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// The folder under the daemon's data folder a read runs in while the person has no Codex folder.
pub(crate) const CODEX_ABSENT_FOLDER_READ_FOLDER: &str = "codex-personal-read";

/// Checks the selected personal folder or maintains the one fixed scratch folder used
/// when it is missing. No host-supplied path can select the folder to remove.
#[derive(Serialize, Deserialize)]
pub(crate) enum ReadFolderAction {
    /// Whether the personal folder is present on its own disk.
    Present(PathBuf),
    /// Start terminal reach, creating only the distribution's default folder.
    Terminal(PathBuf),
    /// Empty and create the scratch folder under the home's hold.
    Prepare,
    /// Release the scratch folder only after the last reader's service stops.
    Retire,
}

impl ReadFolderAction {
    /// Inspect the selected folder on the provider's disk. Only a successful
    /// presence check returns its identity. Maintenance actions return no selection.
    /// A link, junction, non-directory or mount in the scratch location stops the change.
    pub(crate) async fn on_disk(
        self,
        data: &Path,
        guest_personal: Option<(PathBuf, bool)>,
    ) -> io::Result<Option<DirectoryIdentity>> {
        let prepare = match &self {
            Self::Present(folder) | Self::Terminal(folder) => {
                let terminal = matches!(self, Self::Terminal(_));
                if let Some((expected, _)) = &guest_personal {
                    check_guest_personal_folder(folder, expected)?;
                }
                check_personal_folder(data, folder).await?;
                if !terminal {
                    let path = folder.clone();
                    return tokio::task::spawn_blocking(move || {
                        let Some(folder) = real_path(&path).none_if_missing()? else {
                            return Ok(None);
                        };
                        DirectoryIdentity::read(&folder).map(Some)
                    })
                    .await?;
                }
                if matches!(guest_personal, Some((_, true))) {
                    match tokio::fs::create_dir(folder).await {
                        Ok(()) => return Ok(None),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                }
                return if tokio::fs::metadata(folder).await?.is_dir() {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::NotADirectory.into())
                };
            }
            Self::Prepare => true,
            Self::Retire => false,
        };
        let data = data.to_owned();
        let folder = data.join(CODEX_ABSENT_FOLDER_READ_FOLDER);
        // The host owns its hold until retirement. Guest disk work can outlive the
        // transport deadline, so it holds the guest's own key until the write ends.
        let guest_hold = if guest_personal.is_some() {
            Some(
                TRANSIENT_HOLDS
                    .acquire(CodexServiceHome {
                        codex_home: folder.clone(),
                        kind: CodexHomeKind::PersonalFolder,
                    })
                    .await,
            )
        } else {
            None
        };
        tokio::task::spawn_blocking(move || {
            let _hold = guest_hold;
            if !entry_identity(&data)?.is_folder {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            if let Some(entry) = entry_identity(&folder).none_if_missing()? {
                if !entry.is_folder {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                check_no_nested_mounts(&real_path(&folder)?)?;
                remove_tree(&folder)?;
            }
            if prepare {
                create_new_private_folder(&folder)?;
            }
            Ok(None)
        })
        .await?
    }
}

/// What a read on the person's own Codex folder is, which decides the service it runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersonalFolderRead {
    /// Codex's config read, which starts no conversation, so any service on the folder serves it.
    Config,
    /// Codex's config write, served as a read is, which lands in the person's own folder even
    /// where it is absent, Codex then making it.
    Write,
    /// The machine probe starts a conversation that must unload as its connection drops.
    Probe,
}

struct PersonalFolder {
    home: CodexServiceHome,
    source: PathBuf,
    identity: Option<DirectoryIdentity>,
}

impl CodexServiceRegistry {
    /// Opens the selected distribution's terminal folder without accessing its Windows share.
    /// Returns an error if the login changed or the override cannot be used.
    pub(super) async fn ensure_personal_folder(
        &self,
        guest: &GuestHome,
        folder: &Path,
    ) -> Result<(), DriverError> {
        let _selection = ReadFolderAction::Terminal(folder.to_owned())
            .apply(&self.dependencies, Some(guest))
            .await?;
        Ok(())
    }

    fn absent_read_folder(&self, guest: Option<&GuestHome>) -> PathBuf {
        guest
            .map_or_else(
                || self.dependencies.data_folder.clone(),
                |guest| guest.host_path(&guest.data),
            )
            .join(CODEX_ABSENT_FOLDER_READ_FOLDER)
    }

    async fn select_personal_folder(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> Result<PersonalFolder, CodexError> {
        let (home, source) = if let Some(guest) = guest {
            let source = personal_folder(guest);
            let home = CodexServiceHome {
                codex_home: guest.host_path(&source),
                kind: CodexHomeKind::PersonalFolder,
            };
            (home, source)
        } else {
            let home = self.homes.terminal_reach_home();
            let folder = home.codex_home.clone();
            (home, folder)
        };
        let identity = ReadFolderAction::Present(source.clone())
            .apply(&self.dependencies, guest.map(AsRef::as_ref))
            .await?;
        Ok(PersonalFolder {
            home,
            source,
            identity,
        })
    }

    /// Hold the service for an import on the folder identified before startup.
    /// An absent folder has no memory. Fail if the source cannot be identified
    /// reliably or the chosen service is no longer on it.
    pub(crate) async fn hold_personal_import(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> io::Result<Option<(HeldServiceOnHome, PathBuf, DirectoryIdentity)>> {
        let PersonalFolder {
            home,
            source,
            identity,
        } = self
            .select_personal_folder(guest)
            .await
            .map_err(io::Error::other)?;
        let Some(identity) = identity else {
            return Ok(None);
        };
        if identity.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let path = home.codex_home.clone();
        let held = self
            .hold_service(home, None, guest, HomeHold::ServingFirst)
            .await
            .map_err(io::Error::other)?;
        if held.service().home().codex_home.as_os_str() != path.as_os_str() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Some((held, source, identity)))
    }

    /// Runs `read` on a started service on the person's own Codex folder: for a config read the
    /// daemon's service there, the terminal or a joined one, while it serves, else the transient
    /// service on the folder every config read shares while any holds it; for a probe the
    /// terminal service while it serves, else that shared transient service, never a joined
    /// service that may serve the folder. A transient service is stopped once its last read
    /// settled and it is free. With no folder of the person's, either runs on the transient service
    /// shared on an empty folder of the daemon's own, removed once that service stopped. Fails as
    /// the folder cannot be looked at, as the transient service's socket cannot be named or its
    /// folder made, once the daemon is shutting down, as the start fails, and as `read` fails.
    pub(crate) async fn read_on_personal_folder<Answer, Reading>(
        &self,
        guest: Option<&Arc<GuestHome>>,
        purpose: PersonalFolderRead,
        read: impl FnOnce(Arc<CodexService>) -> Reading,
    ) -> Result<Answer, CodexError>
    where
        Reading: Future<Output = Result<Answer, CodexError>>,
    {
        let held = self.hold_personal_service(guest, purpose).await?;
        read(Arc::clone(held.service())).await
    }

    /// Holds the service across a scan and the individual conversations copied from it.
    /// Fails if the folder or service cannot be reached.
    pub(crate) async fn hold_personal_service(
        &self,
        guest: Option<&Arc<GuestHome>>,
        purpose: PersonalFolderRead,
    ) -> Result<HeldServiceOnHome, CodexError> {
        let PersonalFolder { home, identity, .. } = self.select_personal_folder(guest).await?;
        if identity.is_none() && purpose != PersonalFolderRead::Write {
            let stand_in = CodexServiceHome {
                codex_home: self.absent_read_folder(guest.map(AsRef::as_ref)),
                kind: CodexHomeKind::PersonalFolder,
            };
            return self
                .hold_service(stand_in, None, guest, HomeHold::OwnFolder)
                .await;
        }
        let hold = if purpose == PersonalFolderRead::Probe {
            if let Some(service) = self.serving_service_on(&home.codex_home)
                && service.kind() == CodexServiceKind::Terminal
            {
                return self.hold_lasting(service, guest).await;
            }
            HomeHold::TransientOnly
        } else {
            HomeHold::ServingFirst
        };
        self.hold_service(home, None, guest, hold).await
    }

    /// Runs `probe`, the machine probe, on `service`, the one a read on the person's own folder
    /// runs on, where a probe fits it: the terminal service, or a transient one the read started;
    /// otherwise on a service as a [`PersonalFolderRead::Probe`] read takes one. Fails as
    /// [`Self::read_on_personal_folder`] does.
    pub(crate) async fn probe_on_personal_folder<Answer, Probing>(
        &self,
        service: Arc<CodexService>,
        probe: impl FnOnce(Arc<CodexService>) -> Probing,
    ) -> Result<Answer, CodexError>
    where
        Probing: Future<Output = Result<Answer, CodexError>>,
    {
        let is_transient =
            service.kind() == CodexServiceKind::Transient && is_terminal_reach_home(service.home());
        if is_transient || service.kind() == CodexServiceKind::Terminal {
            return probe(service).await;
        }
        self.read_on_personal_folder(
            service.dependencies().guest.as_ref(),
            PersonalFolderRead::Probe,
            probe,
        )
        .await
    }
}

/// Refuse a relative path or a host selection that differs from the guest's current login.
pub(crate) fn check_guest_personal_folder(selected: &Path, expected: &Path) -> io::Result<()> {
    if selected.as_os_str() != expected.as_os_str()
        || !expected
            .to_str()
            .is_some_and(|path| PathRules::Posix.is_absolute(path))
    {
        return Err(io::Error::other("The distribution's Codex folder changed."));
    }
    Ok(())
}
