//! The account's unit file. Only the exact registration written here can be replaced or removed.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use nix::unistd::getuid;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;

use crate::posix::current_user::read_current_user_home;
use crate::posix::file_system::open_directory;
use crate::posix::private_folder::verify_private_file;
use crate::service::ServiceHomeMismatch;
use crate::{ConditionalWrite, HeldFolder, write_file_atomically_while};

/// One name for the CLI's per-account registration.
pub(super) const NAME: &str = "ai-sidekicks.service";

const PREFIX: &str = "\
[Unit]
Description=AI Sidekicks background service

[Service]
Type=exec
NotifyAccess=main
Environment=SIDEKICKS_USER_SERVICE=1
Delegate=yes
Restart=on-failure
RestartPreventExitStatus=SIGKILL
RestartSec=3s
ExecStart=\":";

const SUFFIX: &str = "\"

[Install]
WantedBy=default.target
";

/// A checked, locked unit directory held for one scheduler operation.
pub(super) struct Directory {
    pub(super) path: PathBuf,
    folder: HeldFolder,
    _lock: File,
}

/// A registration still held open through its replacement or removal.
pub(super) struct Unit {
    pub(super) program: PathBuf,
    file: File,
}

impl Directory {
    /// Resolves the native account's systemd user path. Rejects other homes and guest storage.
    pub(super) fn location() -> io::Result<PathBuf> {
        let home = read_current_user_home()?;
        if std::env::home_dir().as_deref() != Some(home.as_path()) {
            return Err(io::Error::other(ServiceHomeMismatch));
        }
        crate::wsl::check_native_storage(&home.join(DAEMON_DATA_FOLDER_NAME))?;
        let default = home.join(".config");
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|path| !path.is_empty())
            .map_or_else(|| default.clone(), PathBuf::from);
        if !base.is_absolute() || base.components().any(|part| part == Component::ParentDir) {
            return Err(io::Error::other(
                "The account's configuration path is invalid.",
            ));
        }
        if base != default {
            match fs::symlink_metadata(default.join("systemd/user").join(NAME)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::other(
                        "An existing background service uses this account's default configuration. \
                     Run the command without XDG_CONFIG_HOME.",
                    ));
                }
            }
        }
        Ok(base.join("systemd/user"))
    }

    /// Locks the directory without changing existing permissions. Rejects redirects and
    /// directories another account can change before making a missing child.
    pub(super) fn open(path: PathBuf, create: bool) -> io::Result<Self> {
        let mut current = PathBuf::new();
        let uid = getuid().as_raw();
        for part in path.components() {
            current.push(part);
            let metadata = match fs::symlink_metadata(&current) {
                Ok(metadata) => metadata,
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    match crate::create_new_private_folder(&current) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(error),
                    }
                    fs::symlink_metadata(&current)?
                }
                Err(error) => return Err(error),
            };
            if !metadata.is_dir()
                || (metadata.uid() != uid && metadata.uid() != 0)
                || metadata.mode() & 0o022 != 0
                || (current == path && metadata.uid() != uid)
            {
                return Err(io::Error::other(format!(
                    "The service folder {} is not a trusted directory for this account.",
                    current.display()
                )));
            }
        }
        let lock = open_directory(&path)?;
        lock.try_lock()?;
        crate::entry_identity::require_named_entry(&path, &lock)?;
        let folder = HeldFolder::open(&path)?;
        Ok(Self {
            path,
            folder,
            _lock: lock,
        })
    }

    /// Loads only a private, unmodified registration. An occupied foreign name fails the read.
    pub(super) fn read(&self) -> io::Result<Option<Unit>> {
        let Some((file, _)) = self
            .folder
            .open_isolated_file(&self.path, Path::new(NAME))?
        else {
            return Ok(None);
        };
        verify_private_file(&file)?;
        let mut contents = String::new();
        (&file).take(16 * 1024).read_to_string(&mut contents)?;
        let program = contents
            .strip_prefix(PREFIX)
            .and_then(|text| text.strip_suffix(SUFFIX))
            .map(|text| PathBuf::from(text.replace("%%", "%")))
            .ok_or_else(conflict)?;
        if file.metadata()?.len() != contents.len() as u64 || unit_contents(&program)? != contents {
            return Err(conflict());
        }
        Ok(Some(Unit { program, file }))
    }

    /// Publishes a complete unit or fails on a conflicting create, edit or replacement.
    pub(super) fn write(&self, previous: Option<&Unit>, contents: &str) -> io::Result<()> {
        let publication = previous.map_or(ConditionalWrite::Create(0o600), |unit| {
            ConditionalWrite::Replace(&unit.file)
        });
        let written = write_file_atomically_while(
            &self.path.join(NAME),
            contents.as_bytes(),
            &self.folder,
            publication,
            || self.is_current(previous),
            |_| true,
        )
        .map_err(io::Error::other)?;
        written.ok_or_else(conflict)?;
        self.folder.flush(&self.path)
    }

    /// Removes the checked registration. Fails on a concurrent edit or removal.
    pub(super) fn remove(&self, unit: &Unit) -> io::Result<()> {
        if !self.folder.remove_regular_file_while(
            &self.path,
            Path::new(NAME),
            &unit.file,
            || self.is_current(Some(unit)),
        )? {
            return Err(conflict());
        }
        self.folder.flush(&self.path)
    }

    fn is_current(&self, previous: Option<&Unit>) -> io::Result<bool> {
        Ok(self.read()?.as_ref().map(|unit| &unit.program) == previous.map(|unit| &unit.program))
    }
}

/// Builds a service that recovers from failures but stays stopped after a final forced kill.
/// Refuses characters systemd rejects in executable names.
pub(super) fn unit_contents(program: &Path) -> io::Result<String> {
    let invalid = || io::Error::other("systemd cannot use this executable path.");
    let path = program.to_str().ok_or_else(invalid)?;
    if !program.is_absolute()
        || path.contains(['\'', '"', '\\', '*', '?', '[', ']'])
        || path.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    // A quoted single word preserves spaces. The ':' prefix disables environment expansion
    // and doubled percent signs protect unit specifiers. No shell interprets the path.
    Ok(format!("{PREFIX}{}{SUFFIX}", path.replace('%', "%%")))
}

/// Refusal when the unit name cannot be attributed to our registration.
pub(super) fn conflict() -> io::Error {
    io::Error::other(format!(
        "Another registration or a changed unit occupies {NAME}."
    ))
}
