//! Windows discovery, distribution channels, WSL 2 paths and the Windows drive path a
//! `/mnt/<drive>` path names. A distribution's folders
//! are reached from Windows at `\\wsl.localhost\<distro>\` or `\\wsl$\<distro>\`, so the path's
//! form says which distribution holds it and where.
//!
//! Windows shows a Linux name holding a character NTFS forbids with that character moved into the
//! private-use range from U+F000, and WSL moves it back when it turns such a path into a Linux one.
//! `unescape_name` does the same, read from WSL 3.0.5's `src/linux/init/escape.cpp`: the
//! character table at lines 27 to 156 and `UnescapePathInplace` at lines 298 to 340, which
//! `UtilWinPathTranslateInternal` in `src/linux/init/util.cpp` runs on a `\\wsl.localhost\` or
//! `\\wsl$\` path. `DistributionPath::windows_path` writes the inverse, as `EscapePathForNt` at
//! line 196 of the same file does. `drive_path_of` is the other way, read from the same release:
//! `CollapsePath` in `src/linux/init/wslpath.cpp`, the drive folders `config.cpp` mounts, and
//! `EscapePathForNt` in `escape.cpp`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
#[cfg(windows)]
use sidekicks_contracts::daemon::lifecycle::DAEMON_KILL_GRACE_MS;
use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_DRAIN_BOUND_MS;
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::release_manifest::{ReleaseVersion, Sha256Hex};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use typed_path::{WindowsComponent, WindowsPath, WindowsPrefix};

use crate::path::rules::PathRules;

mod channel;
mod client;
mod guest;
mod interop;
pub mod loopback;
mod stream;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(crate) use client::woke;
pub use client::{
    LaunchPolicy, WritePolicy, WriteStep, check_writes, cleanup_inventory, configure,
    confirm_relocations, confirm_writes, data_relative, distributions, is_isolated_host, is_live,
    observe, open, request, request_for_check, request_if_running, request_if_running_with,
    rollback, running_distributions, server_disconnect, statuses, stop, unavailable_since,
    write_request, write_with_checks,
};
#[cfg(target_os = "linux")]
pub(crate) use guest::runtime_data;
pub use guest::{
    GuestRequestHold, guest_environment, guest_folders, hold_guest_request, is_isolated_home,
    prepare_guest, runtime_folders, serve, stop_recorded_server,
};
pub use interop::{
    GuestCli, HostCli, InteropDisabled, guest_folder_command, translated_guest_folder,
};
pub use stream::{MAX_FRAME_BYTES, WslReceiver, WslSender, WslStream, read_frame, write_frame};

/// Whether this platform can launch a WSL distribution.
pub const CAN_HOST: bool = cfg!(windows);

/// Whether this spawner can launch distributions on behalf of a configured Windows daemon.
pub fn is_host(spawner: &crate::Spawner) -> bool {
    CAN_HOST && spawner.distributions.host.get().is_some()
}

/// The path Windows opens for a file in a distribution, unchanged for a native file.
pub fn host_path(distribution: Option<&WslPlace>, path: &Path) -> PathBuf {
    match distribution {
        Some(place) => DistributionPath {
            distro: place.distro.as_str().to_owned(),
            linux_path: path.to_string_lossy().into_owned(),
        }
        .windows_path(),
        None => path.to_owned(),
    }
}

/// The path to pass to a program running where the given file lives. A distribution's
/// network share is a Windows-only spelling of the Linux path.
pub fn process_path(path: &Path) -> String {
    distribution_of(path).map_or_else(
        || path.to_string_lossy().into_owned(),
        |location| location.linux_path,
    )
}

/// The Linux daemon mode that serves only its parent over its standard streams.
pub const SERVER_MODE: &str = "wsl";

/// The private server command used when the control stream does not drain.
pub const STOP_SERVER: &str = "stop";

/// One installed distribution runtime whose binary completed its private handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledRuntime {
    /// The release carrying this runtime.
    pub version: ReleaseVersion,
    /// The digest naming its verified folder.
    pub digest: Sha256Hex,
    /// The service home holding the guest data folder, which can differ from the login home.
    pub home: String,
}

const GUEST_HOME_SUFFIX: &str = "/.local/share";

/// The distribution login that owns this service home. An isolated service has its own login.
pub fn login_home(service_home: &str) -> &str {
    service_home
        .strip_suffix(GUEST_HOME_SUFFIX)
        .unwrap_or(service_home)
}

/// The guest storage path in Linux spelling, including when read offline on Windows.
pub fn data_path(service_home: &str) -> String {
    format!("{service_home}/{DAEMON_DATA_FOLDER_NAME}")
}

/// The dedicated guest's run folder in Linux spelling. A distribution already owned by
/// Windows at the login root continues to use the account's normal socket location.
pub fn guest_run_folder(data: &Path) -> Option<String> {
    let profile = data.parent()?.to_str()?;
    (login_home(profile) != profile).then(|| format!("{}/run", data.display()))
}

/// The other profile to exclude when checking credential paths under a Linux login.
/// This is lexical so the caller can check links on the distribution's own disk.
pub fn other_data_folder(data: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    paired_folder(data, &std::env::home_dir()?)
}

fn paired_folder(data: &Path, login: &Path) -> Option<PathBuf> {
    if !login.is_absolute() || is_isolated_home(login) {
        return None;
    }
    let native = login.join(DAEMON_DATA_FOLDER_NAME);
    let guest = login
        .join(GUEST_HOME_SUFFIX.trim_start_matches('/'))
        .join(DAEMON_DATA_FOLDER_NAME);
    if data == native {
        Some(guest)
    } else if data == guest {
        Some(native)
    } else {
        None
    }
}

/// Refuses a guest program operating on native data or a native program taking guest storage.
/// A direct invocation of the guest daemon need not inherit any WSL environment variables.
pub fn check_native_storage(data: &Path) -> io::Result<()> {
    if cfg!(target_os = "linux") {
        return check_linux_storage(data, &std::env::current_exe()?);
    }
    Ok(())
}

fn check_linux_storage(data: &Path, program: &Path) -> io::Result<()> {
    if guest::runtime_data(program).is_some() {
        return Err(io::Error::other(
            "The Windows-managed WSL runtime cannot use a Linux service's data.",
        ));
    }
    match std::fs::symlink_metadata(data.join(".windows-owner")) {
        Ok(_) => Err(io::Error::other("Windows owns this WSL data folder.")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The host's last verified runtime in each distribution, also used by offline operations.
pub trait RuntimeStore: Send + Sync {
    /// The last successful installation for this distribution.
    fn installed(&self, place: WslPlace) -> BoxFuture<'_, io::Result<Option<InstalledRuntime>>>;

    /// Updates affected sessions and retires records of removed distributions.
    fn report(&self, change: Availability) -> BoxFuture<'_, io::Result<()>>;

    /// Replaces the record only after a successful handshake and CLI selection.
    fn record(&self, place: WslPlace, runtime: InstalledRuntime) -> BoxFuture<'_, io::Result<()>>;
}

/// A change affecting sessions that belong to a distribution.
pub enum Availability {
    /// The complete inventory, including stopped distributions.
    Inventory(Vec<WslPlace>),
    /// Two consecutive attempts to reach WSL expired.
    NotAnswering {
        /// When the host suspended launches, even if the notice is delivered later.
        since: WireInstant,
    },
    /// The server exhausted its restart attempts.
    RestartFailed {
        /// The affected distribution.
        place: WslPlace,
        /// The last launch error, absent when the launch timed out silently.
        error: Option<FreeFormText<ERROR_MESSAGE_MAX_LEN>>,
    },
}

/// The files owned by an installation that is being removed.
#[derive(Clone, Copy, Debug)]
pub enum StorageRemoval<'a> {
    /// Remove the runtime and its command link, keeping session data.
    Uninstall,
    /// Also remove only the service's own guest storage.
    Erase {
        /// Top-level folders owned by the service and its registered drivers.
        folders: &'a [String],
        /// The file identifying a backup destination, even after a settings change.
        backup_lock: &'a str,
        /// The folder where the service itself creates a repository per chat.
        workspaces: &'a str,
    },
}

/// Unmounts and removes an installation after shutdown. Fails if the guest home or its
/// Windows owner does not match, or if the platform cannot run the cleanup.
pub async fn remove_storage(
    spawner: &crate::Spawner,
    place: &WslPlace,
    home: &str,
    data: &Path,
    held: &crate::HeldFolder,
    is_isolated: bool,
    action: StorageRemoval<'_>,
) -> io::Result<()> {
    #[cfg(windows)]
    let removal = {
        held.require_named_entry(data)?;
        client::check_storage_removal(spawner, data, is_isolated)?;
        windows::remove_storage(spawner, place, home, data, held, is_isolated, action)
    };
    #[cfg(not(windows))]
    let removal = {
        let _ = (spawner, place, home, data, held, is_isolated, action);
        std::future::ready(Err(io::ErrorKind::Unsupported.into()))
    };
    removal.await
}

/// The C library found in a guest, independent of the Windows host.
#[derive(Clone, Copy)]
pub enum RuntimeLibrary {
    /// GNU libc.
    Glibc,
    /// musl libc.
    Musl,
}

impl RuntimeLibrary {
    /// The archive and installer spelling for this library.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Glibc => "glibc",
            Self::Musl => "musl",
        }
    }
}

/// One archive selected by the host's installed release for a guest launch.
pub struct RuntimeArchive {
    /// Local archive to copy into the distribution.
    pub path: PathBuf,
    /// Expected digest checked in the guest before extraction.
    pub digest: Sha256Hex,
}

/// The daemon's private distribution storage and the release it is starting.
pub struct RuntimeConfig {
    /// The host data folder the guest reads through the private mount.
    pub data: PathBuf,
    /// Whether the daemon owns an isolated fixture home.
    pub is_isolated: bool,
    /// The release supplied by the host.
    pub version: ReleaseVersion,
    /// Resolve the local runtime for this service image off the async worker.
    pub archive: fn(RuntimeLibrary) -> io::Result<RuntimeArchive>,
    /// Durable installation facts owned by the host.
    pub store: Arc<dyn RuntimeStore>,
}

/// A typed request family handled by one guest service.
pub trait Operation: Serialize {
    /// The service's HTTP path component, shared by its caller and dispatcher.
    const SERVICE: &'static str;
}

/// A distribution reported by Windows, including those still using WSL 1.
#[derive(Clone, Debug)]
pub struct Distribution {
    /// The exact name used to launch the distribution.
    pub place: WslPlace,
    /// Whether using it would avoid a cold boot.
    pub is_running: bool,
    /// The WSL generation hosting the distribution.
    pub version: u8,
    /// Whether WSL selected this as the default distribution.
    pub is_default: bool,
}

/// The distribution's local storage and its private view of the Windows store.
#[derive(Clone, Debug)]
pub struct GuestFolders {
    /// The login home used for command lookup, personal settings and the folder picker.
    pub login: PathBuf,
    /// The local Linux data folder.
    pub data: PathBuf,
    /// Where Windows data is mounted for the account.
    pub mounted_data: PathBuf,
    // Clones share the original runtime's selections through queued guest work.
    local_root: Arc<crate::HeldFolder>,
    mounted_root: Arc<crate::HeldFolder>,
}

/// Per-spawner host channels or guest storage, shared by all child launches.
#[derive(Default)]
pub(crate) struct Registry {
    host: OnceLock<client::Host>,
    running: OnceLock<tokio::sync::watch::Sender<Vec<WslPlace>>>,
    guest: OnceLock<(GuestFolders, crate::LoginEnvironment)>,
}

const ISOLATED_HOME_PREFIX: &str = "/tmp/sidekicks-";
const ISOLATED_ID_LENGTH: usize = 32;
/// Time allowed for a guest request, including any publication handshake.
pub const CALL_DEADLINE: Duration = Duration::from_secs(30);
const DRAIN: Duration = Duration::from_millis(DAEMON_STOP_DRAIN_BOUND_MS);
#[cfg(windows)]
const STOP_SERVER_BOUND: Duration = Duration::from_millis(DAEMON_KILL_GRACE_MS)
    .saturating_add(crate::pinned_process::KILL_WAIT_BOUND)
    .saturating_add(Duration::from_secs(2));
const READY_DEADLINE: Duration = Duration::from_secs(10);
const STREAM_WINDOW: u32 = 1024 * 1024;
const CONNECTION_WINDOW: u32 = 16 * STREAM_WINDOW;
const FRAME_BUDGET: usize = 32 * 1024 * 1024;
const CONTROL: &str = "control";
const OBSERVE: &str = "observe";
const READY_PREFIX: &str = "sidekicks-wsl ";
const MOUNT_FOLDER: &str = "windows";
const MARKER_PREFIX: &str = ".wsl-mount-";
type MountProof = [u8; 32];

// Only the name travels to the guest. The final owner, including a write
// outliving its cancelled handshake, removes the original file by handle.
#[cfg(windows)]
struct MountChallenge {
    file: Option<std::fs::File>,
    path: PathBuf,
    parent: crate::HeldFolder,
}

#[cfg(windows)]
impl MountChallenge {
    fn name(&self) -> io::Result<&str> {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid_data("invalid mount check name"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Ready {
    protocol_version: String,
    release: ReleaseVersion,
    pid: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Control {
    Stop,
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// The mounted drive roots offered by the Windows folder picker. Fails if the system cannot
/// report its drives.
pub fn drive_roots() -> io::Result<Vec<PathBuf>> {
    #[cfg(windows)]
    return windows::drive_roots();
    #[cfg(not(windows))]
    Ok(Vec::new())
}

/// A folder inside a WSL distribution, read from its Windows form: the distribution's name and
/// the folder's Linux path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DistributionPath {
    /// The distribution's name, as the path spells it. A share matches without regard to case, so
    /// the caller matches it against `wsl -l` the same way and keeps the list's spelling.
    pub distro: String,
    /// The folder's absolute Linux path, `/` for the distribution's root.
    pub linux_path: String,
}

/// The distribution and Linux path a `\\wsl$\<distro>\…` or `\\wsl.localhost\<distro>\…` path
/// names, either slash, the host in any ASCII case, or its verbatim `\\?\UNC\…` form; `None` for
/// any other path. Names that are not UTF-8 read lossily.
pub fn distribution_of(folder_path: &Path) -> Option<DistributionPath> {
    let components = WindowsPath::new(folder_path.as_os_str().as_encoded_bytes()).components();
    let Some(WindowsPrefix::UNC(server, share) | WindowsPrefix::VerbatimUNC(server, share)) =
        components.prefix_kind()
    else {
        return None;
    };
    let is_wsl_server =
        server.eq_ignore_ascii_case(b"wsl$") || server.eq_ignore_ascii_case(b"wsl.localhost");
    if !is_wsl_server || share.is_empty() {
        return None;
    }
    let distro = String::from_utf8_lossy(share).into_owned();
    let mut linux_path = String::new();
    for component in components {
        let name: &[u8] = match component {
            WindowsComponent::Normal(name) => name,
            WindowsComponent::ParentDir => b"..",
            WindowsComponent::Prefix(_) | WindowsComponent::RootDir | WindowsComponent::CurDir => {
                continue;
            }
        };
        linux_path.push('/');
        linux_path.push_str(&String::from_utf8_lossy(&unescape_name(name)));
    }
    if linux_path.is_empty() {
        linux_path.push('/');
    }
    Some(DistributionPath { distro, linux_path })
}

/// The Windows drive path a `/mnt/<drive>/…` path names, as `wslpath -w` reads it under WSL's
/// default drive mounts, or `None` for any other path. The path is folded first (`..` above the
/// root refused), the drive is one lower-case letter, and each character WSL escapes moves to the
/// private-use range: `/mnt/c/a:b` gives `C:\a\u{F03A}b`.
pub fn drive_path_of(path: &str) -> Option<String> {
    let names = absolute_components(path)?;
    let [mount, drive, rest @ ..] = names.as_slice() else {
        return None;
    };
    let [letter @ b'a'..=b'z'] = drive.as_bytes() else {
        return None;
    };
    if *mount != "mnt" {
        return None;
    }
    let separator = PathRules::Windows.separator();
    let mut drive_path = format!("{}:{separator}", char::from(letter.to_ascii_uppercase()));
    for (index, name) in rest.iter().enumerate() {
        if index > 0 {
            drive_path.push(separator);
        }
        drive_path.extend(name.chars().map(escape_for_windows));
    }
    Some(drive_path)
}

fn absolute_components(path: &str) -> Option<Vec<&str>> {
    // A `//` start is a UNC share to Windows, never a drive mount.
    let rooted = path
        .strip_prefix('/')
        .filter(|rest| !rest.starts_with('/'))?;
    let mut names = Vec::new();
    for name in rooted.split('/') {
        match name {
            "" | "." => {}
            ".." => {
                names.pop()?;
            }
            name => names.push(name),
        }
    }
    Some(names)
}

/// A distribution's drive aliases, deepest first. A non-drive mount masks its parent.
#[derive(Serialize, Deserialize)]
pub struct DriveMounts {
    aliases: Vec<(String, Option<PathBuf>)>,
    unavailable: bool,
}

impl DriveMounts {
    /// Read in the guest's own namespace. Fails if the mount table cannot be read.
    pub fn read() -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let entries = crate::linux::mount_info::drive_locations()?;
            Ok(Self {
                aliases: entries
                    .into_iter()
                    .filter_map(|(point, root)| {
                        Some((point.into_os_string().into_string().ok()?, root))
                    })
                    .collect(),
                unavailable: false,
            })
        }
        #[cfg(not(target_os = "linux"))]
        Err(io::ErrorKind::Unsupported.into())
    }

    /// An exited guest may have written through any drive. Keep default mount spellings
    /// for exact edit matches when the guest can no longer report its aliases.
    pub fn unavailable() -> Self {
        Self {
            aliases: Vec::new(),
            unavailable: true,
        }
    }

    /// Resolve an absolute guest spelling to its mounted Windows entry, preserving escaped names.
    pub fn windows_path(&self, guest: &Path) -> Option<PathBuf> {
        if self.unavailable {
            return drive_path_of(guest.to_str()?).map(PathBuf::from);
        }
        let names = absolute_components(guest.to_str()?)?;
        for (point, root) in &self.aliases {
            let mut remaining = names.iter().copied();
            if point
                .split('/')
                .filter(|name| !name.is_empty())
                .all(|name| remaining.next() == Some(name))
            {
                let mut path = root.clone()?;
                path.extend(remaining.map(escape_name));
                return Some(path);
            }
        }
        None
    }

    /// Whether a process in this distribution can write to this Windows subtree.
    pub fn reaches(&self, path: &Path) -> bool {
        let rules = PathRules::Windows;
        let observed = rules.comparable_components(path);
        self.unavailable
            || self
                .aliases
                .iter()
                .filter_map(|(_, root)| root.as_ref())
                .any(|root| observed.starts_with(&rules.comparable_components(root)))
    }
}

impl DistributionPath {
    /// The folder's Windows form, `\\wsl.localhost\<distro>\` and each name of the Linux path, a
    /// character WSL escapes moved to U+F000 plus that character; `distribution_of` reads it back.
    pub fn windows_path(&self) -> PathBuf {
        let names: Vec<String> = self
            .linux_path
            .split('/')
            .filter(|name| !name.is_empty())
            .map(escape_name)
            .collect();
        PathBuf::from(format!(
            r"\\wsl.localhost\{}\{}",
            self.distro,
            names.join(r"\")
        ))
    }
}

// `character` as WSL writes it into a Windows name: moved to U+F000 plus itself where WSL escapes
// it, else as it is.
fn escape_for_windows(character: char) -> char {
    match u8::try_from(character) {
        Ok(byte) if is_escaped_by_wsl(byte) => char::from_u32(0xF000 | u32::from(byte))
            .expect("U+F001 to U+F07F are Unicode scalar values"),
        _ => character,
    }
}

/// Whether WSL moves `byte` into the private-use range on Windows: a control character other than
/// NUL, which a Linux name cannot hold, or one of `"*:<>?\|`.
const fn is_escaped_by_wsl(byte: u8) -> bool {
    matches!(
        byte,
        0x01..=0x1F | b'"' | b'*' | b':' | b'<' | b'>' | b'?' | b'\\' | b'|'
    )
}

/// `name` with each character WSL escapes moved into the private-use range from U+F000.
fn escape_name(name: &str) -> String {
    name.chars().map(escape_for_windows).collect()
}

/// `name` with each character of the escaped range, U+F000 to U+F07F, put back where its low bits
/// spell a character WSL escapes; every other character, a full-width `：` among them, is kept.
fn unescape_name(name: &[u8]) -> Vec<u8> {
    let mut unescaped = Vec::with_capacity(name.len());
    let mut index = 0;
    while index < name.len() {
        if let [0xEF, second, third, ..] = name[index..] {
            let character = ((second & 0x01) << 6) | (third & 0x3F);
            if second & 0xFE == 0x80 && third & 0xC0 == 0x80 && is_escaped_by_wsl(character) {
                unescaped.push(character);
                index += 3;
                continue;
            }
        }
        unescaped.push(name[index]);
        index += 1;
    }
    unescaped
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rstest::rstest;

    use super::{DistributionPath, distribution_of, drive_path_of};

    #[cfg(target_os = "linux")]
    #[rstest]
    #[case::before_linux_first_run(false)]
    #[case::existing_linux_profile(true)]
    fn preparing_and_erasing_a_guest_leaves_the_linux_service_alone(
        #[case] has_profile: bool,
    ) -> std::io::Result<()> {
        use std::fs;
        use std::os::unix::fs::DirBuilderExt as _;
        use std::process::Command;

        use sidekicks_contracts::daemon::backup::{
            BACKUP_DATABASE_FILE_NAME, BACKUP_DEFAULT_FOLDER_NAME,
        };

        use super::{DAEMON_DATA_FOLDER_NAME, GUEST_HOME_SUFFIX, MOUNT_FOLDER};

        let login = tempfile::tempdir()?;
        let native = login.path().join(DAEMON_DATA_FOLDER_NAME);
        let database = native.join(BACKUP_DATABASE_FILE_NAME);
        if has_profile {
            fs::create_dir(&native)?;
            fs::write(&database, "Linux")?;
        }
        let run = |step: &str, args: &[&str]| {
            let script = format!("{}{step}", include_str!("wsl/windows/paths.sh"));
            Command::new("/bin/sh")
                .env_clear()
                .env("HOME", login.path())
                .args(["-c", &script, "sidekicks"])
                .args(args)
                .output()
        };
        let prepared = run(
            include_str!("wsl/windows/prepare.sh"),
            &[
                "",
                DAEMON_DATA_FOLDER_NAME,
                MOUNT_FOLDER,
                "owner",
                BACKUP_DATABASE_FILE_NAME,
                BACKUP_DEFAULT_FOLDER_NAME,
                "",
                GUEST_HOME_SUFFIX,
            ],
        )?;
        let output = String::from_utf8_lossy(&prepared.stdout);
        assert!(prepared.status.success(), "{output}");
        let (home, _) = output.split_once('\0').expect("guest home");
        let guest = PathBuf::from(super::data_path(home));
        assert_eq!(Path::new(super::login_home(home)), login.path());
        assert_eq!(
            super::paired_folder(&native, login.path()).as_ref(),
            Some(&guest)
        );
        assert_eq!(
            super::paired_folder(&guest, login.path()).as_ref(),
            Some(&native)
        );
        assert_eq!(super::paired_folder(&database, login.path()), None);
        super::check_native_storage(&native)?;
        assert!(super::check_native_storage(&guest).is_err());
        let digest = "a".repeat(64);
        let runtime = guest.join("runtime").join(format!("sha256-{digest}"));
        fs::DirBuilder::new().mode(0o700).create(&runtime)?;
        fs::write(runtime.join(".bundle-digest"), digest)?;
        fs::create_dir(runtime.join("bin"))?;
        assert!(
            super::check_linux_storage(&native, &runtime.join("bin/sidekicks-daemon")).is_err()
        );
        let program = runtime.join("bin/sidekicks");
        fs::write(&program, "Windows")?;
        let selected = run(
            include_str!("wsl/windows/select.sh"),
            &[
                super::login_home(home),
                runtime.to_str().expect("runtime path"),
            ],
        )?;
        assert!(
            selected.status.success(),
            "{}",
            String::from_utf8_lossy(&selected.stdout)
        );
        let bin = login.path().join(".local/bin");
        let windows = bin.join("sidekicks-windows");
        assert_eq!(fs::read_link(&windows)?, program);
        let linux = bin.join("sidekicks");
        assert!(!linux.is_symlink());
        fs::write(&linux, "Linux")?;
        let folder = super::guest_run_folder(&guest).expect("private guest socket");
        fs::create_dir(&folder)?;
        fs::write(Path::new(&folder).join("daemon.token"), "Windows")?;
        let erase = |owner: &str| {
            let remove = |phase: &str| {
                run(
                    include_str!("wsl/windows/remove.sh"),
                    &[
                        "",
                        DAEMON_DATA_FOLDER_NAME,
                        MOUNT_FOLDER,
                        owner,
                        home,
                        "erase",
                        BACKUP_DATABASE_FILE_NAME,
                        BACKUP_DEFAULT_FOLDER_NAME,
                        GUEST_HOME_SUFFIX,
                        phase,
                        "backup.lock",
                        "workspaces",
                        "run",
                    ],
                )
            };
            let selected = remove("select")?;
            if !selected.status.success() {
                return Ok::<_, std::io::Error>(selected);
            }
            let text = String::from_utf8_lossy(&selected.stdout);
            let (key, _) = text.split_once('\0').expect("guest storage identity");
            remove(key)
        };
        assert!(!erase("unrelated")?.status.success());
        assert!(guest.exists());
        let erased = erase("owner")?;
        assert!(
            erased.status.success(),
            "{}",
            String::from_utf8_lossy(&erased.stdout)
        );
        assert!(!guest.exists());
        assert!(!windows.is_symlink());
        assert_eq!(fs::read_to_string(&linux)?, "Linux");
        if has_profile {
            assert_eq!(fs::read_to_string(&database)?, "Linux");
        } else {
            assert!(!native.exists());
        }
        Ok(())
    }

    #[rstest]
    #[case::wsl_localhost(r"\\wsl.localhost\Ubuntu\home\me\x", Some(("Ubuntu", "/home/me/x")))]
    #[case::private_use_f000("\\\\wsl$\\Ubuntu\\a\u{F000}b", Some(("Ubuntu", "/a\u{F000}b")))]
    #[case::verbatim(r"\\?\UNC\wsl.localhost\Ubuntu\x", Some(("Ubuntu", "/x")))]
    #[case::no_share(r"\\wsl$\", None)]
    #[case::another_server(r"\\server\Ubuntu\home", None)]
    fn reads_the_distribution_and_linux_path_a_wsl_path_names(
        #[case] path: &str,
        #[case] expected: Option<(&str, &str)>,
    ) {
        let expected = expected.map(|(distro, linux_path)| DistributionPath {
            distro: distro.to_owned(),
            linux_path: linux_path.to_owned(),
        });
        assert_eq!(distribution_of(Path::new(path)), expected);
    }

    // Kills: the escape skipped (`escaped_colon` writes `a:b`), `/` kept as the separator
    // (`nested`), a `\\wsl$\` host (every literal), and an escape the reader does not invert.
    #[rstest]
    #[case::root("Ubuntu", "/", r"\\wsl.localhost\Ubuntu\")]
    #[case::escaped_colon("Ubuntu", "/a:b", "\\\\wsl.localhost\\Ubuntu\\a\u{F03A}b")]
    #[case::escaped_backslash("Ubuntu", "/a\\b", "\\\\wsl.localhost\\Ubuntu\\a\u{F05C}b")]
    #[case::private_use_kept("Ubuntu", "/a\u{F000}b", "\\\\wsl.localhost\\Ubuntu\\a\u{F000}b")]
    fn writes_the_windows_path_of_a_folder_inside_a_distribution(
        #[case] distro: &str,
        #[case] linux_path: &str,
        #[case] expected: &str,
    ) {
        let folder = DistributionPath {
            distro: distro.to_owned(),
            linux_path: linux_path.to_owned(),
        };
        let windows_path = folder.windows_path();
        assert_eq!(windows_path, PathBuf::from(expected));
        assert_eq!(distribution_of(&windows_path), Some(folder));
    }

    // Killed by the `/` to `\` join dropped (the first case), the root's `\` dropped (`/mnt/c`),
    // the fold dropped (the two `..` cases that land, and `/mnt/c/..`), `..` let stop at the root
    // (`/../mnt/c/x`), the escape dropped (`a:b`, `a\b`), any one character or either case taken
    // (`/mnt/1/x`, `/mnt/C/x`), any name taken (`cc`, `wsl`), any first folder taken (`/home/c/x`,
    // `/MNT/c/x`), or `//` read as the form.
    #[rstest]
    #[case::drive_path("/mnt/c/repos/app", Some(r"C:\repos\app"))]
    #[case::folded_into_another_drive("/mnt/c/../d/x", Some(r"D:\x"))]
    #[case::escaped_backslash(r"/mnt/c/a\b", Some("C:\\a\u{F05C}b"))]
    #[case::folded_out_of_the_drive("/mnt/c/..", None)]
    #[case::above_the_root("/../mnt/c/x", None)]
    #[case::upper_case_drive("/mnt/C/x", None)]
    #[case::unc_start("//mnt/c/x", None)]
    fn reads_the_drive_path_a_drive_mount_path_names(
        #[case] path: &str,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(drive_path_of(path).as_deref(), expected);
    }
}
