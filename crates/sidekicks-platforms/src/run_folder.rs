//! The daemon's run folder: the person's own folder holding the session token the daemon writes at
//! each start and every client presents, the status file that records why a start failed, and on
//! macOS and Linux the local socket the daemon binds and every client connects to; on Windows that
//! socket is the person's own named pipe. Each platform resolves the folder and checks it is
//! private before any bind or byte.

use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
pub use sidekicks_contracts::daemon::lifecycle::{ISOLATED_HOME_OPTION, ISOLATED_SERVICE_MODE};

use crate::entry_identity::EntryIdentity;
#[cfg(unix)]
use crate::posix::private_folder::verify_private_file as verify_run_file;
#[cfg(unix)]
use crate::posix::run_folder::{account_run_paths, isolated_run_folder, native_account_home};
#[cfg(windows)]
use crate::windows::known_folder::native_account_home;
#[cfg(windows)]
use crate::windows::private_folder::verify_run_file;
#[cfg(windows)]
use crate::windows::run_folder::{account_run_paths, check_isolated_path, isolated_run_folder};
use crate::{
    HeldFolder, RunFile, check_private_run_folder, daemon_run_folder, entry_identity, real_path,
};

/// The run folder's name, and the start of the names derived from it: the folder in the session's
/// runtime folder on Linux, the application's folder on Windows, its named pipe, and the user's
/// own folder on a volume.
pub(crate) const RUN_FOLDER_NAME: &str = "ai-sidekicks";

// The askpass program's socket's name in the run folder.
const ASKPASS_SOCKET_FILE_NAME: &str = "askpass.sock";

/// Who wrote the private manual-stop record. Only a service can acknowledge
/// the request that reached it. A later client can also stop an absent service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ManualStopSource {
    /// The service accepted Stop before giving up its listener.
    Service = 1,
    /// A client completed a missing record or is forcing an ending.
    Client = 2,
}

impl ManualStopSource {
    const NONCE_BYTES: usize = 16;

    /// Decode the source and nonce together. Fail on a torn or unrecognized record.
    pub fn decode(record: &[u8]) -> io::Result<(Self, [u8; Self::NONCE_BYTES])> {
        let Some((&tag, nonce)) = record.split_first() else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let source = [Self::Service, Self::Client]
            .into_iter()
            .find(|source| *source as u8 == tag)
            .ok_or(io::ErrorKind::InvalidData)?;
        let nonce = nonce
            .try_into()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok((source, nonce))
    }
}

/// The daemon belonging to the account or to a private fixture home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonInstance {
    /// The current account's ordinary daemon.
    Account,
    /// A daemon started under its own fixture home.
    Isolated(IsolatedDaemonHome),
}

/// A private fixture home validated against the filesystem and the current account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedDaemonHome {
    path: PathBuf,
    identity: EntryIdentity,
}

/// The run folder, the daemon's local socket, its token file and its status file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonRunFolder {
    /// The folder itself.
    pub folder_path: PathBuf,
    /// The local socket the daemon binds: a socket file in the folder on macOS and Linux or a
    /// named pipe for this instance on Windows.
    pub socket_path: PathBuf,
    /// The session token file, rewritten with a new token at every daemon start.
    pub token_path: PathBuf,
    /// The service status file, which records one of three facts for the clients to read with no
    /// daemon to ask: why its last start failed, the stop under way or why its last stop failed.
    pub status_path: PathBuf,
}

/// Why the run folder is not private to this account.
#[derive(Debug, thiserror::Error)]
pub enum RunFolderRefused {
    /// The folder could not be read, `NotFound` among the reasons.
    #[error("the run folder {} could not be read", folder.display())]
    Read {
        /// The folder checked.
        folder: PathBuf,
        /// The read's failure.
        #[source]
        source: io::Error,
    },
    /// The path names a link, a file, or a folder owned by an account that may not hold it.
    #[error(
        "the run folder {} is a link, a file or a folder owned by an account that may not hold it",
        folder.display()
    )]
    NotOwnFolder {
        /// The folder checked.
        folder: PathBuf,
    },
    /// The folder lets its group or other accounts in.
    #[error(
        "the run folder {} is open to other accounts (mode {mode:o}); it must be 700",
        folder.display()
    )]
    OpenToOthers {
        /// The folder checked.
        folder: PathBuf,
        /// Its permission bits.
        mode: u32,
    },
    /// The folder's access list grants access to an account outside the trusted owners.
    #[error("the run folder {} lets {account} in", folder.display())]
    OpenToAccount {
        /// The folder checked.
        folder: PathBuf,
        /// The account's SDDL identifier when available, or a description of the grant.
        account: String,
    },
}

impl DaemonInstance {
    /// Selects an isolated daemon on an existing, absolute, owner-private fixture directory.
    /// Fails for the account's home, an overlap with the account's run or data folder, or an
    /// unsafe fixture path.
    pub fn isolated(home: &Path) -> io::Result<Self> {
        if !home.is_absolute()
            || home.parent().is_none()
            || home.components().any(|part| part == Component::ParentDir)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the isolated daemon home must be below a filesystem root without parent steps",
            ));
        }
        let identity = private_home_identity(home)?;
        let path = real_path(home)?;
        if private_home_identity(&path)? != identity {
            return Err(home_changed(&path));
        }
        let instance = Self::Isolated(IsolatedDaemonHome { path, identity });
        instance.run_folder()?;
        Ok(instance)
    }

    /// Resolves this instance's run folder. An isolated home's replacement, unsafe run folder or
    /// unbindable socket path is refused.
    pub fn run_folder(&self) -> io::Result<DaemonRunFolder> {
        let Self::Isolated(home) = self else {
            return daemon_run_folder();
        };
        if private_home_identity(&home.path)? != home.identity {
            return Err(home_changed(&home.path));
        }
        check_account_separation(home)?;
        let folder = isolated_run_folder(&home.path, home.identity)?;
        if let Some(parent) = folder.hold_private_if_present().map_err(privacy_error)? {
            for name in [
                DaemonRunFolder::TOKEN_FILE_NAME,
                DaemonRunFolder::STATUS_FILE_NAME,
            ] {
                drop(parent.open_isolated_file(&folder.folder_path, Path::new(name))?);
            }
        }
        Ok(folder)
    }

    /// The canonical home the isolated daemon uses for its data, where the instance has one.
    pub fn isolated_home(&self) -> Option<&Path> {
        match self {
            Self::Account => None,
            Self::Isolated(home) => Some(&home.path),
        }
    }
}

#[cfg(target_os = "linux")]
impl IsolatedDaemonHome {
    /// The validated home path and entry identity used to name the instance's shell cgroups.
    pub(crate) fn path_and_identity(&self) -> (&Path, EntryIdentity) {
        (&self.path, self.identity)
    }
}

impl HeldFolder {
    /// Confirm that this private run directory still has its original name,
    /// owner and access. Preserve the filesystem error or report denied access.
    pub fn verify_private_run_folder(&self, path: &Path) -> io::Result<()> {
        self.require_named_entry(path)?;
        check_privacy(path)?;
        self.require_named_entry(path)
    }
}

impl DaemonRunFolder {
    /// A writer tag and a fresh nonce for each manual stop.
    pub const MANUAL_STOP_BYTES: usize = 1 + ManualStopSource::NONCE_BYTES;

    /// The session token file's name in this folder.
    pub const TOKEN_FILE_NAME: &str = "daemon.token";

    /// The service status file's name in this folder.
    pub const STATUS_FILE_NAME: &str = "service-status.json";

    /// The local socket and the two files its clients read from the run folder.
    pub(crate) fn with_socket(folder_path: PathBuf, socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            token_path: folder_path.join(Self::TOKEN_FILE_NAME),
            status_path: folder_path.join(Self::STATUS_FILE_NAME),
            folder_path,
        }
    }

    /// Hold an existing private folder for child operations. Only initial absence
    /// returns none. Refuse an unsafe or displaced directory.
    pub fn hold_private_if_present(&self) -> Result<Option<HeldFolder>, RunFolderRefused> {
        let read_error = |source| RunFolderRefused::Read {
            folder: self.folder_path.clone(),
            source,
        };
        // Only the initial no-follow lookup can establish absence. Once an entry
        // exists, NotFound can also mean the checked directory lost its name.
        let entry = match entry_identity(&self.folder_path) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(read_error(error)),
        };
        check_private_run_folder(&self.folder_path)?;
        let parent = HeldFolder::open(&self.folder_path).map_err(read_error)?;
        if !entry.is_folder || parent.identity().map_err(read_error)? != entry.identity {
            return Err(RunFolderRefused::NotOwnFolder {
                folder: self.folder_path.clone(),
            });
        }
        parent
            .require_named_entry(&self.folder_path)
            .map_err(read_error)?;
        Ok(Some(parent))
    }

    /// Recheck that this private folder is still the one held by the caller.
    /// Fail on a change of name, owner or access.
    pub fn verify_parent(&self, parent: &HeldFolder) -> io::Result<()> {
        parent.verify_private_run_folder(&self.folder_path)
    }

    /// Check the selected folder and one direct child by identity and access before use.
    /// Refuse a displaced entry, another name for the file or an unsafe owner or grant.
    pub fn verify_file(&self, parent: &HeldFolder, path: &Path, file: &File) -> io::Result<()> {
        if path.parent() != Some(self.folder_path.as_path()) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.verify_parent(parent)?;
        verify_run_file(file)?;
        crate::entry_identity::require_named_entry(path, file)?;
        parent.require_named_entry(&self.folder_path)
    }

    /// Notify supervisors already following this instance. A new app opening reads
    /// this as its baseline. Return the published nonce, or none for a superseded
    /// stop. Fail on unsafe entries or I/O errors.
    pub fn record_manual_stop_while(
        &self,
        source: ManualStopSource,
        current: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<Option<[u8; ManualStopSource::NONCE_BYTES]>> {
        let mut nonce = [0; ManualStopSource::NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        let mut record = [0; Self::MANUAL_STOP_BYTES];
        record[0] = source as u8;
        record[1..].copy_from_slice(&nonce);
        if let Some(publication) = RunFile::ManualStop
            .replace_while(self, &record, current)
            .map_err(io::Error::other)?
        {
            drop(publication.finish(self)?);
            return Ok(Some(nonce));
        }
        Ok(None)
    }

    /// Clear an earlier status without reading its contents. Missing entries are harmless.
    /// Refuse a link, a shared or unsafe file, a displaced entry or a failed removal.
    pub fn remove_status_file(&self) -> io::Result<()> {
        if let Some(parent) = self.hold_private_if_present().map_err(privacy_error)? {
            self.remove_file(&parent, &self.folder_path.join(Self::STATUS_FILE_NAME))?;
        }
        Ok(())
    }

    /// Consume the previous restart's private history before interpreting it.
    /// A failed read or a later crash cannot reopen the same tabs a second time.
    pub fn take_terminal_history(&self) -> io::Result<Option<File>> {
        let Some(parent) = self.hold_private_if_present().map_err(io::Error::other)? else {
            return Ok(None);
        };
        let history = RunFile::TerminalHistory;
        let Some((file, facts)) =
            parent.open_isolated_file(&self.folder_path, Path::new(history.name()))?
        else {
            return Ok(None);
        };
        self.remove_selected_file(&parent, &history.path(self), &file, facts)?;
        Ok(Some(file))
    }

    /// Remove a private run file only while it still names the selected entry.
    /// Refuse a change in parent, identity, access or file metadata during cleanup.
    pub(crate) fn remove_file(&self, parent: &HeldFolder, path: &Path) -> io::Result<()> {
        let name = path
            .strip_prefix(&self.folder_path)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let Some((file, facts)) = parent.open_isolated_file(&self.folder_path, name)? else {
            return Ok(());
        };
        self.remove_selected_file(parent, path, &file, facts)
    }

    /// Remove a selected file while it still owns this name and has its original facts.
    /// Fail on a changed file, unsafe name, changed access or removal error.
    pub(crate) fn remove_selected_file(
        &self,
        parent: &HeldFolder,
        path: &Path,
        file: &File,
        facts: crate::FileFacts,
    ) -> io::Result<()> {
        self.verify_file(parent, path, file)?;
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        parent.remove_regular_file_while(&self.folder_path, name, file, || {
            self.verify_file(parent, path, file)?;
            if crate::file_facts_of(file)? != facts {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(true)
        })?;
        Ok(())
    }

    /// The askpass socket to prepare at startup, when the platform binds one in the run folder.
    pub fn askpass_socket_path(&self) -> Option<PathBuf> {
        cfg!(unix).then(|| askpass_socket_path(&self.folder_path))
    }
}

/// The filesystem address used by the Unix askpass listener.
pub fn askpass_socket_path(run_folder: &Path) -> PathBuf {
    run_folder.join(ASKPASS_SOCKET_FILE_NAME)
}

fn private_home_identity(home: &Path) -> io::Result<EntryIdentity> {
    #[cfg(windows)]
    check_isolated_path(home)?;
    check_privacy(home)?;
    let entry = entry_identity(home)?;
    if !entry.is_folder {
        return Err(home_changed(home));
    }
    Ok(entry.identity)
}

fn check_privacy(folder: &Path) -> io::Result<()> {
    check_private_run_folder(folder).map_err(privacy_error)
}

fn privacy_error(refusal: RunFolderRefused) -> io::Error {
    let kind = match &refusal {
        RunFolderRefused::Read { source, .. } => source.kind(),
        RunFolderRefused::NotOwnFolder { .. }
        | RunFolderRefused::OpenToOthers { .. }
        | RunFolderRefused::OpenToAccount { .. } => io::ErrorKind::PermissionDenied,
    };
    io::Error::new(kind, refusal)
}

fn check_account_separation(home: &IsolatedDaemonHome) -> io::Result<()> {
    let account_home = native_account_home()?;
    let account_run = account_run_paths(&account_home)?;
    if resolved_folder_identity(&account_home)? == Some(home.identity) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the account's home cannot be used as an isolated daemon home",
        ));
    }
    let account_data = account_home.join(DAEMON_DATA_FOLDER_NAME);
    let protected = std::iter::once(account_data).chain(account_run);
    for folder in protected {
        // An absent account folder can still be below the fixture's home. A directory identity
        // also catches an alternate spelling or an alias that leads to the same directory.
        let overlaps = has_matching_ancestor(&folder, home.identity)?
            || match resolved_folder_identity(&folder)? {
                Some(identity) => has_matching_ancestor(&home.path, identity)?,
                None => false,
            };
        if overlaps {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the isolated daemon home overlaps the account's folder {}",
                    folder.display()
                ),
            ));
        }
    }
    Ok(())
}

fn has_matching_ancestor(path: &Path, identity: EntryIdentity) -> io::Result<bool> {
    for ancestor in path.ancestors() {
        if resolved_folder_identity(ancestor)? == Some(identity) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn resolved_folder_identity(path: &Path) -> io::Result<Option<EntryIdentity>> {
    match real_path(path).and_then(|resolved| entry_identity(&resolved)) {
        Ok(entry) => Ok(entry.is_folder.then_some(entry.identity)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn home_changed(home: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("the isolated daemon home {} changed", home.display()),
    )
}
