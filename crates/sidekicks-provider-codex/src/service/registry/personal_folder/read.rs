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
//! apply. Terminal identity requires a fresh service because a running one can retain
//! the previous terminal login after a sign-in or sign-out elsewhere.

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
use sidekicks_provider::driver::mcp_server::write::McpConfigSelection;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::check_personal_folder;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::account_home_read::{HeldServiceOnHome, HomeHold};
use crate::service::registry::transient::{TRANSIENT_HOLDS, TransientUse};
use crate::service::registry::{CodexServiceRegistry, is_terminal_reach_home, personal_folder};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// The folder under the daemon's data folder a read runs in while the person has no Codex folder.
pub(crate) const CODEX_ABSENT_FOLDER_READ_FOLDER: &str = "codex-personal-read";

/// Checks the selected personal folder or maintains the one fixed scratch folder used
/// when it is missing. No host-supplied path can select the folder to remove.
#[derive(Serialize, Deserialize)]
pub(crate) enum ReadFolderAction {
    /// Whether the personal folder is present on its own disk.
    Present(PathBuf),
    /// Identify the resolved home on its own disk, even before a first write.
    Selection(PathBuf),
    /// Start terminal reach, creating only the distribution's default folder.
    Terminal(PathBuf),
    /// Empty and create the scratch folder under the home's hold.
    Prepare,
    /// Release the scratch folder only after the last reader's service stops.
    Retire,
}

/// Evidence returned by the installation that owns the personal folder.
#[derive(Serialize, Deserialize)]
pub(crate) enum FolderReading {
    /// An existing home for an ordinary read.
    Present {
        /// Resolved by the operating system where Codex runs.
        root: PathBuf,
        /// Identity on that same disk.
        identity: DirectoryIdentity,
    },
    /// The selected location and any existing home for an MCP mutation.
    Selection {
        /// The resolved path and the identity of its parent, including for an absent home.
        location: [u8; 32],
        /// The directory itself, if present.
        directory: Option<DirectoryIdentity>,
    },
}

fn read_selection(path: &Path) -> io::Result<FolderReading> {
    // A dangling final link must never be treated as a folder that can be created.
    let present = path.symlink_metadata().none_if_missing()?.is_some();
    let resolved = if present {
        real_path(path)?
    } else {
        real_location(path)?
    };
    if sidekicks_platforms::distribution_of(&resolved).is_some() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let parent = DirectoryIdentity::read(resolved.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let directory = present
        .then(|| DirectoryIdentity::read(&resolved))
        .transpose()?;
    if parent.is_ambiguous()
        || directory.is_some_and(DirectoryIdentity::is_ambiguous)
        || real_location(path)? != resolved
        || path.symlink_metadata().none_if_missing()?.is_some() != present
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(&mut hash, &(resolved, parent))?;
    Ok(FolderReading::Selection {
        location: *hash.finalize().as_bytes(),
        directory,
    })
}

impl ReadFolderAction {
    /// Inspect the selected folder on the provider's disk. Maintenance actions return no selection.
    /// A link, junction, non-directory or mount in the scratch location stops the change.
    pub(crate) async fn on_disk(
        self,
        data: &Path,
        guest_personal: Option<(PathBuf, bool)>,
    ) -> io::Result<Option<FolderReading>> {
        let prepare = match &self {
            Self::Present(folder) | Self::Selection(folder) | Self::Terminal(folder) => {
                if let Some((expected, _)) = &guest_personal {
                    check_guest_personal_folder(folder, expected)?;
                }
                check_personal_folder(data, folder).await?;
                if matches!(self, Self::Selection(_)) {
                    return read_within_ceiling(folder, read_selection).await.map(Some);
                }
                if matches!(self, Self::Present(_)) {
                    return read_within_ceiling(folder, |path| {
                        let Some(folder) = real_path(path).none_if_missing()? else {
                            return Ok(None);
                        };
                        if sidekicks_platforms::distribution_of(&folder).is_some() {
                            return Err(io::ErrorKind::InvalidInput.into());
                        }
                        Ok(Some(FolderReading::Present {
                            identity: DirectoryIdentity::read(&folder)?,
                            root: folder,
                        }))
                    })
                    .await;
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

/// The personal folder selected before a service starts, even for an absent home.
pub(crate) struct PersonalFolder {
    home: CodexServiceHome,
    /// The login's own spelling on the disk where the provider runs.
    source: PathBuf,
    /// Resolved root at selection, before a writer may create an absent folder.
    resolved: Option<PathBuf>,
    /// The selected directory, absent when reads use an empty stand-in.
    identity: Option<DirectoryIdentity>,
    /// Pinned for MCP mutations before startup can create the home or follow a new link.
    location: Option<[u8; 32]>,
}

impl PersonalFolder {
    /// The login's spelling on its own disk, including while the folder is absent.
    pub(crate) fn source(&self) -> &Path {
        &self.source
    }

    /// Where a reader must find the user layer. A stand-in supplies no personal files.
    pub(crate) fn original(&self) -> Option<(&Path, DirectoryIdentity)> {
        self.resolved.as_deref().zip(self.identity)
    }

    /// Bind a read to the installation, the provider's own spelling and its directory.
    /// For a missing home the read-only stand-in never becomes a write destination.
    pub(crate) async fn selection(
        &mut self,
        registry: &CodexServiceRegistry,
        guest: Option<&GuestHome>,
    ) -> Result<McpConfigSelection, CodexError> {
        let Some(FolderReading::Selection {
            location,
            directory,
        }) = ReadFolderAction::Selection(self.source.clone())
            .apply(&registry.dependencies, guest)
            .await?
        else {
            return Err(changed_folder(None));
        };
        if directory != self.identity {
            return Err(changed_folder(None));
        }
        self.location = Some(location);
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(&self.home.codex_home, &self.source, location))
            .map_err(|error| changed_folder(Some(Box::new(error))))?;
        Ok(McpConfigSelection::Folder {
            location: *hash.finalize().as_bytes(),
            directory: self.identity,
        })
    }

    /// Recheck the selected login and disk before a write and after a provider read.
    /// Starting a write service may have just created a previously absent folder.
    pub(crate) async fn verify(
        &mut self,
        service: &CodexService,
        purpose: PersonalFolderRead,
    ) -> Result<(), CodexError> {
        let services = service.dependencies();
        let guest = services.guest.as_deref();
        let source = guest.map_or_else(|| services.personal_home.current(), personal_folder);
        let host = guest.map_or_else(|| source.clone(), |guest| guest.host_path(&source));
        let writing = purpose == PersonalFolderRead::Write;
        if self.source.as_os_str() != source.as_os_str()
            || self.home.codex_home.as_os_str() != host.as_os_str()
            || ((writing || self.identity.is_some())
                && service.home().codex_home.as_os_str() != host.as_os_str())
        {
            return Err(changed_folder(None));
        }
        let Some(FolderReading::Selection {
            location,
            directory,
        }) = ReadFolderAction::Selection(source)
            .apply(services, guest)
            .await?
        else {
            return Err(changed_folder(None));
        };
        if self.location != Some(location)
            || (directory != self.identity && !(writing && self.identity.is_none()))
        {
            return Err(changed_folder(None));
        }
        self.identity = directory;
        Ok(())
    }
}

fn changed_folder(cause: Option<Box<dyn std::error::Error + Send + Sync>>) -> CodexError {
    CodexError::Transport {
        detail: "The Codex settings folder changed.".to_owned(),
        cause,
    }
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

    /// Read the personal directory identity from the selected login on its own disk.
    pub(crate) async fn select_personal_folder(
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
        let (resolved, identity) = match ReadFolderAction::Present(source.clone())
            .apply(&self.dependencies, guest.map(AsRef::as_ref))
            .await?
        {
            Some(FolderReading::Present { root, identity }) => (Some(root), Some(identity)),
            Some(FolderReading::Selection { .. }) => return Err(changed_folder(None)),
            None => (None, None),
        };
        Ok(PersonalFolder {
            home,
            source,
            resolved,
            identity,
            location: None,
        })
    }

    /// Ask a newly started Codex which login the terminal folder holds. Wait for any earlier
    /// transient to retire, then bind the read to the same directory and connection throughout.
    /// An absent profile stays absent. Refuse a changed selection or a failed provider read.
    pub(crate) async fn read_terminal_identity<Answer>(
        &self,
        read: impl AsyncFnOnce(&CodexAppServerConnection) -> Result<Option<Answer>, DriverError>,
    ) -> Result<Option<Answer>, DriverError> {
        let guest = self.passive_guest().await?;
        let mut folder = self.select_personal_folder(guest.as_ref()).await?;
        if folder.original().is_none() {
            return Ok(None);
        }
        let hold = TRANSIENT_HOLDS.acquire(folder.home.clone()).await;
        let hold = self.settle_prior_transient(hold).await?;
        let _selection = folder.selection(self, guest.as_deref()).await?;
        let held = self.transient_service(
            hold,
            guest.as_ref().map(|guest| (guest, folder.source())),
            TransientUse::Private,
        )?;
        let service = held.service();
        service
            .ensure_started(self.dependencies.startup_timeout)
            .await?;
        let connection = service.connection()?;
        let reading = read(&connection).await?;
        folder.verify(service, PersonalFolderRead::Config).await?;
        if !Arc::ptr_eq(&connection, &service.connection()?) {
            return Ok(None);
        }
        Ok(reading)
    }

    /// Hold the service for an import on the folder identified before startup.
    /// An absent folder has no memory. Fail if the source cannot be identified
    /// reliably or the chosen service is no longer on it.
    pub(crate) async fn hold_personal_import(
        &self,
        guest: Option<&Arc<GuestHome>>,
    ) -> io::Result<Option<(HeldServiceOnHome, PathBuf, DirectoryIdentity)>> {
        let selection = self
            .select_personal_folder(guest)
            .await
            .map_err(io::Error::other)?;
        let Some(identity) = selection.identity else {
            return Ok(None);
        };
        if identity.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let held = self
            .hold_selected_personal_service(guest, PersonalFolderRead::Config, &selection)
            .await
            .map_err(io::Error::other)?;
        Ok(Some((held, selection.source, identity)))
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
        let selection = self.select_personal_folder(guest).await?;
        self.hold_selected_personal_service(guest, purpose, &selection)
            .await
    }

    /// Hold the service on the original selection through startup, including a shared
    /// stand-in for an absent folder. Fail if the login now selects a different folder.
    pub(crate) async fn hold_selected_personal_service(
        &self,
        guest: Option<&Arc<GuestHome>>,
        purpose: PersonalFolderRead,
        selection: &PersonalFolder,
    ) -> Result<HeldServiceOnHome, CodexError> {
        let home = selection.home.clone();
        let identity = selection.identity;
        let source = &selection.home.codex_home;
        if guest.is_none() && self.personal_home().as_os_str() != source.as_os_str() {
            return Err(changed_folder(None));
        }
        let held = if identity.is_none() && purpose != PersonalFolderRead::Write {
            let stand_in = CodexServiceHome {
                codex_home: self.absent_read_folder(guest.map(AsRef::as_ref)),
                kind: CodexHomeKind::PersonalFolder,
            };
            self.hold_service(stand_in, None, guest, HomeHold::OwnFolder(source))
                .await?
        } else if purpose == PersonalFolderRead::Probe {
            if let Some(service) = self.serving_service_on(&home.codex_home)
                && service.kind() == CodexServiceKind::Terminal
            {
                self.hold_lasting(service, guest).await?
            } else {
                self.hold_service(home, None, guest, HomeHold::TransientOnly)
                    .await?
            }
        } else {
            self.hold_service(home, None, guest, HomeHold::ServingFirst)
                .await?
        };
        let service = held.service();
        if service.launch_personal_home().as_os_str() != source.as_os_str()
            || service.dependencies().personal_home.current().as_os_str() != source.as_os_str()
        {
            return Err(changed_folder(None));
        }
        Ok(held)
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
