//! The daemon's run folder on macOS and Linux: resolved from the home folder and, on Linux, the
//! session's runtime folder, as desktop main resolves it, and checked to be private before the
//! daemon binds and before a client writes its first byte, since a folder another account made
//! could hold a stand-in socket and a token of its own.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nix::unistd::getuid;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;

use crate::entry_identity::{EntryIdentity, require_named_entry};
use crate::posix::current_user::read_current_user_home;
use crate::posix::entry_identity::entry_identity;
use crate::posix::error_codes::is_link_loop;
use crate::posix::file_system::open_directory;
use crate::posix::private_folder::{
    FolderAccess, create_missing_private_folders, create_private_folder, make_owned_folder_private,
    read_folder_access,
};
use crate::posix::socket::path::check_socket_path;
use crate::run_folder::{DaemonRunFolder, RUN_FOLDER_NAME, RunFolderRefused, askpass_socket_path};

// The local socket's file name in the run folder.
const SOCKET_FILE_NAME: &str = "daemon.sock";

// The run folder's name inside the service's data folder.
const RUN_SUBFOLDER_NAME: &str = "run";

// On Linux the session's runtime folder, whose account-daemon path starts beneath it.
const RUNTIME_FOLDER_VARIABLE: &str = "XDG_RUNTIME_DIR";

/// The mode a file in the run folder is made with, less the umask: the person's alone, and on
/// Linux also sticky, which tells a session manager that cleans the runtime folder to keep it.
#[cfg(target_os = "linux")]
pub const RUN_FOLDER_FILE_MODE: u32 = 0o1600;

/// The mode a file in the run folder is made with, less the umask: the person's alone.
#[cfg(target_os = "macos")]
pub const RUN_FOLDER_FILE_MODE: u32 = 0o600;

/// The run folder of this process's user, from its home folder and environment. Fails with
/// `NotFound` when no home folder is known.
pub fn daemon_run_folder() -> io::Result<DaemonRunFolder> {
    #[cfg(target_os = "linux")]
    if let Some(data) = crate::wsl::runtime_data(&std::env::current_exe()?) {
        // Hooks can have a stripped environment. Take the profile from the installed
        // program even if the login shell did not pass on the distribution name.
        let profile = data
            .parent()
            .ok_or_else(|| io::Error::other("no WSL service home"))?;
        check_private_run_folder(data).map_err(io::Error::other)?;
        if crate::HeldFolder::open(data)?
            .open_isolated_file(data, Path::new(".windows-owner"))?
            .is_none()
        {
            return Err(io::Error::other("the WSL service has no Windows owner"));
        }
        if crate::wsl::is_isolated_home(profile) {
            return crate::DaemonInstance::isolated(profile)?.run_folder();
        }
        if let Some(folder) = crate::wsl::guest_run_folder(data) {
            let folder = PathBuf::from(folder);
            let socket = folder.join(SOCKET_FILE_NAME);
            return Ok(DaemonRunFolder::with_socket(folder, socket));
        }
        // Windows can already own the login root. Keep its normal socket location.
        return Ok(resolve_daemon_run_folder(
            |name| std::env::var_os(name),
            profile,
        ));
    }
    let home = std::env::home_dir().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "this account has no home folder")
    })?;
    Ok(resolve_daemon_run_folder(
        |name| std::env::var_os(name),
        &home,
    ))
}

/// The session's runtime folder, a short folder of this user's alone: on Linux `$XDG_RUNTIME_DIR`
/// where it names an absolute path, since a relative one is no folder a child can be handed;
/// `None` on macOS, which keeps none.
pub fn session_runtime_folder() -> Option<PathBuf> {
    std::env::var_os(RUNTIME_FOLDER_VARIABLE)
        .map(PathBuf::from)
        .filter(|folder| cfg!(target_os = "linux") && folder.is_absolute())
}

/// The home the user database gives this account, even if the process overrides its home.
pub(crate) fn native_account_home() -> io::Result<PathBuf> {
    read_current_user_home()
}

/// The account run folders an isolated home must avoid, from the native home and runtime roots.
pub(crate) fn account_run_paths(account_home: &Path) -> io::Result<Vec<PathBuf>> {
    let mut folders = vec![resolve_daemon_run_folder(|_| None, account_home).folder_path];
    if cfg!(target_os = "linux") {
        let runtime_folders = [
            Some(OsString::from(format!("/run/user/{}", getuid().as_raw()))),
            std::env::var_os(RUNTIME_FOLDER_VARIABLE),
        ];
        for runtime in runtime_folders
            .into_iter()
            .flatten()
            .filter(|path| !path.is_empty())
        {
            folders.push(std::path::absolute(join_name(runtime, RUN_FOLDER_NAME))?);
        }
    }
    Ok(folders)
}

/// Resolves the run folder from the fixture home and its own Linux runtime root.
pub(crate) fn isolated_run_folder(
    home: &Path,
    _identity: EntryIdentity,
) -> io::Result<DaemonRunFolder> {
    let runtime = home.join(RUN_SUBFOLDER_NAME).into_os_string();
    let resolved = resolve_daemon_run_folder(
        |name| (name == RUNTIME_FOLDER_VARIABLE).then(|| runtime.clone()),
        home,
    );
    let parent = resolved
        .folder_path
        .parent()
        .expect("the fixture run folder has a parent");
    match entry_identity(parent) {
        Ok(entry) if entry.is_folder => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the isolated run-folder parent {} is not a directory",
                    parent.display()
                ),
            ));
        }
        Err(error) => return Err(error),
    }
    check_socket_path(&askpass_socket_path(&resolved.folder_path))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    Ok(resolved)
}

/// Make missing folders private and restore owner-only permissions on the run folder.
/// Refuse a final link with `InvalidInput`, a foreign owner with `PermissionDenied`,
/// or a directory that cannot be opened and kept under its name during the change.
pub fn create_private_run_folder(folder: &Path) -> io::Result<()> {
    // A trailing separator would make the last name an intermediate component.
    let folder = folder.components().as_path();
    let opened = match open_directory(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            create_missing_private_folders(folder)?;
            open_directory(folder)?
        }
        Err(error)
            if (error.kind() == io::ErrorKind::NotADirectory || is_link_loop(&error))
                && fs::symlink_metadata(folder)?.is_symlink() =>
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is a link, so it is not made private", folder.display()),
            ));
        }
        result => result?,
    };
    make_owned_folder_private(folder, &opened)
}

/// Require the user's own private directory without following a final link. Report
/// read failures separately from a wrong owner or access granted by mode or access list.
pub fn check_private_run_folder(folder: &Path) -> Result<(), RunFolderRefused> {
    let folder = folder.components().as_path();
    let read_error = |source| RunFolderRefused::Read {
        folder: folder.to_path_buf(),
        source,
    };
    let not_owned = || RunFolderRefused::NotOwnFolder {
        folder: folder.to_path_buf(),
    };
    let opened = match open_directory(folder) {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotADirectory || is_link_loop(&error) => {
            return Err(not_owned());
        }
        Err(error) => return Err(read_error(error)),
    };
    let access = read_folder_access(&opened).map_err(read_error)?;
    require_named_entry(folder, &opened).map_err(read_error)?;
    match access {
        FolderAccess::OwnerOnly => Ok(()),
        FolderAccess::OtherOwner => Err(not_owned()),
        FolderAccess::SharedMode(mode) => Err(RunFolderRefused::OpenToOthers {
            folder: folder.to_path_buf(),
            mode,
        }),
        #[cfg(target_os = "macos")]
        FolderAccess::SharedAccessList => Err(RunFolderRefused::OpenToAccount {
            folder: folder.to_path_buf(),
            account: "another account through its access list".to_owned(),
        }),
    }
}

/// The run folder under the home folder `home`, with the environment read through
/// `read_variable`: on Linux `$XDG_RUNTIME_DIR/ai-sidekicks` when it is set and not empty, else
/// `<home>/.ai-sidekicks/run`; on macOS always the latter, since nothing cleans it there.
pub(crate) fn resolve_daemon_run_folder(
    read_variable: impl Fn(&str) -> Option<OsString>,
    home: &Path,
) -> DaemonRunFolder {
    let runtime_folder = read_variable(RUNTIME_FOLDER_VARIABLE).filter(|value| !value.is_empty());
    let folder_path = match runtime_folder {
        Some(runtime_folder) if cfg!(target_os = "linux") => {
            join_name(runtime_folder, RUN_FOLDER_NAME)
        }
        _ => {
            join_name(home.as_os_str().to_owned(), DAEMON_DATA_FOLDER_NAME).join(RUN_SUBFOLDER_NAME)
        }
    };
    let socket_path = folder_path.join(SOCKET_FILE_NAME);
    DaemonRunFolder::with_socket(folder_path, socket_path)
}

// `folder`, with one trailing `/` removed when it is longer than one byte, then `/` and `name`,
// byte for byte as desktop main joins them.
fn join_name(folder: OsString, name: &str) -> PathBuf {
    let mut bytes = folder.into_vec();
    if bytes.len() > 1 && bytes.last() == Some(&b'/') {
        bytes.pop();
    }
    bytes.push(b'/');
    bytes.extend_from_slice(name.as_bytes());
    PathBuf::from(OsString::from_vec(bytes))
}

impl DaemonRunFolder {
    /// The terminal HTTP address and any private short folder it needs for the listener's life.
    pub fn bridge_address(&self) -> io::Result<(PathBuf, Option<tempfile::TempDir>)> {
        let address = std::path::absolute(&self.folder_path)?.join("bridge.sock");
        if check_socket_path(&address).is_ok() && address.to_str().is_some() {
            return Ok((address, None));
        }
        let folder = crate::short_socket_folder()?;
        create_private_folder(folder.path())?;
        Ok((folder.path().join("bridge.sock"), Some(folder)))
    }

    /// Binds the bridge in the owner's private runtime directory with owner-only socket access.
    pub fn bind_bridge(address: &Path) -> io::Result<crate::LocalSocketListener> {
        check_socket_path(address).map_err(io::Error::other)?;
        let listener = crate::bind_socket_listener(address)?;
        fs::set_permissions(address, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use serde::Deserialize;

    use super::{check_private_run_folder, create_private_run_folder, resolve_daemon_run_folder};
    use crate::run_folder::RunFolderRefused;

    fn mode_of(folder: &Path) -> u32 {
        fs::symlink_metadata(folder)
            .expect("the folder reads")
            .permissions()
            .mode()
            & 0o777
    }

    /// The run-folder case table, one file for every system's cases.
    const CASES: &str = include_str!("../../tests/fixtures/run-folder.json");

    /// A system, its runtime-folder variable (`null` where unset), the home folder and the run
    /// folder they resolve.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct PosixCase {
        system: System,
        runtime_folder: Option<String>,
        home: String,
        folder: String,
    }

    /// The system a case resolves on, in Node's spelling.
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    #[serde(rename_all = "lowercase")]
    enum System {
        Linux,
        Darwin,
    }

    /// The table's macOS and Linux half.
    #[derive(Deserialize)]
    struct RunFolderCases {
        posix: Vec<PosixCase>,
    }

    #[test]
    fn resolves_the_runtime_folder_on_linux_and_the_home_folder_otherwise() {
        let cases: RunFolderCases = serde_json::from_str(CASES).expect("the cases read");
        let system = if cfg!(target_os = "linux") {
            System::Linux
        } else {
            System::Darwin
        };
        let cases: Vec<PosixCase> = cases
            .posix
            .into_iter()
            .filter(|case| case.system == system)
            .collect();
        assert!(!cases.is_empty(), "the table holds cases for {system:?}");

        for case in cases {
            let resolved = resolve_daemon_run_folder(
                |name| {
                    (name == "XDG_RUNTIME_DIR")
                        .then(|| case.runtime_folder.clone())
                        .flatten()
                        .map(OsString::from)
                },
                Path::new(&case.home),
            );

            // Compared as bytes: a path's own equality ignores a doubled or trailing `/`.
            let folder = &case.folder;
            let context = format!("{:?} under {}", case.runtime_folder, case.home);
            assert_eq!(
                resolved.folder_path.as_os_str(),
                OsStr::new(folder),
                "{context}"
            );
            assert_eq!(
                resolved.socket_path.as_os_str(),
                OsStr::new(&format!("{folder}/daemon.sock")),
                "{context}"
            );
            assert_eq!(
                resolved.token_path.as_os_str(),
                OsStr::new(&format!("{folder}/daemon.token")),
                "{context}"
            );
            assert_eq!(
                resolved.status_path.as_os_str(),
                OsStr::new(&format!("{folder}/service-status.json")),
                "{context}"
            );
        }
    }

    #[test]
    fn a_run_folder_must_be_private_and_must_not_be_a_link_or_file() {
        let scratch = tempfile::tempdir().expect("a scratch folder");
        let folder = scratch.path().join("run");
        create_private_run_folder(&folder).expect("a private run folder is made");
        check_private_run_folder(&folder).expect("a private folder is admitted");

        let link = scratch.path().join("link");
        symlink(&folder, &link).expect("the link is made");
        let file = scratch.path().join("file");
        fs::write(&file, b"").expect("the file is made");
        fs::set_permissions(&file, Permissions::from_mode(0o600)).expect("the mode is set");

        let link_refusal = check_private_run_folder(&link).expect_err("a link is refused");
        let file_refusal = check_private_run_folder(&file).expect_err("a file is refused");

        assert!(
            matches!(link_refusal, RunFolderRefused::NotOwnFolder { .. }),
            "{link_refusal:?}"
        );
        assert!(
            matches!(file_refusal, RunFolderRefused::NotOwnFolder { .. }),
            "{file_refusal:?}"
        );

        for mode in [0o750, 0o701] {
            fs::set_permissions(&folder, Permissions::from_mode(mode)).expect("the mode is set");
            let refusal = check_private_run_folder(&folder).expect_err("an open folder is refused");
            assert!(
                matches!(
                    refusal,
                    RunFolderRefused::OpenToOthers { mode: refused, .. } if refused == mode
                ),
                "{refusal:?}"
            );
        }

        let refusal = create_private_run_folder(&link).expect_err("the link is refused");

        assert_eq!(refusal.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(mode_of(&folder), 0o701);
    }
}
