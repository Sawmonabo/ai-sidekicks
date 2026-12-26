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
    HeldFolder, check_isolated_file, check_private_run_folder, daemon_run_folder, entry_identity,
    real_path,
};

/// The run folder's name, and the start of the names derived from it: the folder in the session's
/// runtime folder on Linux, the application's folder on Windows, its named pipe, and the user's
/// own folder on a volume.
pub(crate) const RUN_FOLDER_NAME: &str = "ai-sidekicks";

/// The session token file's name in the run folder.
pub(crate) const SESSION_TOKEN_FILE_NAME: &str = "daemon.token";

// The askpass program's socket's name in the run folder.
const ASKPASS_SOCKET_FILE_NAME: &str = "askpass.sock";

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
        if folder.check_private_if_present().map_err(privacy_error)? {
            for name in [SESSION_TOKEN_FILE_NAME, DaemonRunFolder::STATUS_FILE_NAME] {
                check_isolated_file(&folder.folder_path, Path::new(name))?;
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

impl DaemonRunFolder {
    /// The service status file's name in this folder.
    pub const STATUS_FILE_NAME: &str = "service-status.json";

    /// The local socket and the two files its clients read from the run folder.
    pub(crate) fn with_socket(folder_path: PathBuf, socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            token_path: folder_path.join(SESSION_TOKEN_FILE_NAME),
            status_path: folder_path.join(Self::STATUS_FILE_NAME),
            folder_path,
        }
    }

    /// Check a run folder even when no socket answers. A missing folder needs no creation.
    /// Refuse any other lookup failure or a folder that is not private to this account.
    pub fn check_private_if_present(&self) -> Result<bool, RunFolderRefused> {
        // Only the initial no-follow lookup can establish absence. Once an entry
        // exists, NotFound can also mean the checked directory lost its name.
        if let Err(source) = std::fs::symlink_metadata(&self.folder_path) {
            if source.kind() == io::ErrorKind::NotFound {
                return Ok(false);
            }
            return Err(RunFolderRefused::Read {
                folder: self.folder_path.clone(),
                source,
            });
        }
        check_private_run_folder(&self.folder_path)?;
        Ok(true)
    }

    /// Check the selected folder and status file by identity and access before using them.
    /// Refuse a displaced entry, another name for the file or an unsafe owner or grant.
    pub fn verify_status_file(&self, parent: &HeldFolder, file: &File) -> io::Result<()> {
        parent.require_named_entry(&self.folder_path)?;
        check_privacy(&self.folder_path)?;
        verify_run_file(file)?;
        crate::entry_identity::require_named_entry(&self.status_path, file)?;
        parent.require_named_entry(&self.folder_path)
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
