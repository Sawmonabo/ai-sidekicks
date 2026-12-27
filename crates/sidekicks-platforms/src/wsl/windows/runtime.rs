//! Stages the bundled Linux runtime by digest. Paths travel as positional arguments to fixed
//! programs. Only the private drive mount runs as root and it runs no installed runtime code.

use std::io;
use std::os::windows::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::daemon::backup::{BACKUP_DATABASE_FILE_NAME, BACKUP_DEFAULT_FOLDER_NAME};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::status::{DAEMON_STATUS_TEXT_MAX_LEN, DaemonWslRollback};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::wire::text::BoundedText;
use tokio::fs;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::time::timeout;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

use super::{capture_input, command, completed, decode, prepare_command, valid_name};
use crate::windows::file_system::hold_parents;
use crate::windows::process_user::read_user_sid_text;
use crate::windows::run_folder::check_isolated_path;
use crate::wsl::channel::{PendingScript, PendingSetup};
use crate::wsl::client::{DistributionStopped, LaunchPolicy, Purpose};
use crate::wsl::{
    Distribution, DistributionPath, GUEST_HOME_SUFFIX, ISOLATED_HOME_PREFIX, ISOLATED_ID_LENGTH,
    InstalledRuntime, MARKER_PREFIX, MOUNT_FOLDER, MountChallenge, READY_DEADLINE, RuntimeArchive,
    RuntimeConfig, RuntimeLibrary, SERVER_MODE, StorageRemoval, data_path, invalid_data,
    login_home,
};
use crate::{HeldFolder, PipeChild, Spawner, check_private_run_folder, real_path};

const COLD_DEADLINE: Duration = Duration::from_secs(60);
const PREPARE: &str = concat!(include_str!("paths.sh"), include_str!("prepare.sh"));
const REMOVE: &str = concat!(include_str!("paths.sh"), include_str!("remove.sh"));
const MOUNT: &str = include_str!("mount.sh");
const INSTALL: &str = concat!(include_str!("paths.sh"), include_str!("install.sh"));
const SELECT: &str = concat!(include_str!("paths.sh"), include_str!("select.sh"));

#[derive(Clone, Copy)]
struct Target<'a> {
    spawner: &'a Spawner,
    distro: &'a str,
    policy: LaunchPolicy,
    purpose: Purpose,
}

enum Mount<'a> {
    Verify,
    Create(&'a mut PendingSetup),
    Remove(&'a str),
}

struct Source {
    // The mount and its proof must name the same private folder the access check saw.
    parents: Arc<Vec<std::fs::File>>,
    path: String,
    owner: String,
    isolated: String,
}

struct Profile {
    home: String,
    user: u32,
    group: u32,
    library: RuntimeLibrary,
    mounted: bool,
}

pub(in crate::wsl) async fn launch<T, F>(
    spawner: &Spawner,
    distribution: &Distribution,
    storage: &RuntimeConfig,
    policy: LaunchPolicy,
    setup: &mut PendingSetup,
    handshake: impl Fn(PipeChild, String, ReleaseVersion, Arc<MountChallenge>) -> F,
) -> io::Result<(T, Option<DaemonWslRollback>)>
where
    F: Future<Output = io::Result<T>>,
{
    let place = &distribution.place;
    let distro = place.distro.as_str();
    let target = Target {
        spawner,
        distro,
        policy,
        purpose: Purpose::Work,
    };
    let installed = storage.store.installed(place.clone()).await?;
    let source = private_source(&storage.data, storage.is_isolated).await?;
    let bound = if distribution.is_running {
        READY_DEADLINE
    } else {
        COLD_DEADLINE
    };
    let previous_home = installed
        .as_ref()
        .map_or("", |runtime| runtime.home.as_str());
    let profile = timeout(bound, prepare(target, &source, previous_home)).await??;
    let mount = format!("{}/{MOUNT_FOLDER}", data_path(&profile.home));
    let action = if profile.mounted {
        Mount::Verify
    } else {
        Mount::Create(setup)
    };
    let marker = mount_private(target, &source, &profile, &mount, action).await?;
    let marker = Arc::new(marker);
    let result = async {
        // Digest folders are immutable. Keep the last working record through every failed step,
        // including cancellation while the distribution starts.
        let resolve = storage.archive;
        let library = profile.library;
        let archive = tokio::task::spawn_blocking(move || resolve(library)).await?;
        let previous = installed.as_ref().filter(|old| match &archive {
            Ok(archive) => old.digest != archive.digest,
            Err(_) => old.version != storage.version,
        });
        let attempt = async {
            let archive = archive?;
            let current = InstalledRuntime {
                version: storage.version.clone(),
                digest: archive.digest.clone(),
                home: profile.home.clone(),
            };
            let folder = runtime_folder(&current);
            let bytes = fs::metadata(&archive.path).await?.len();
            let copy_time = Duration::from_secs(bytes.div_ceil(4 * 1024 * 1024));
            timeout(
                READY_DEADLINE + copy_time,
                install(target, &archive, &folder, profile.library.as_str()),
            )
            .await??;
            let (child, executable) = start(target, &current).await?;
            let channel = handshake(
                child,
                executable,
                current.version.clone(),
                Arc::clone(&marker),
            )
            .await?;
            Ok::<_, io::Error>((channel, current))
        }
        .await;
        match (attempt, previous) {
            (Ok((channel, current)), previous) => {
                timeout(READY_DEADLINE, select(target, &current, previous, setup)).await??;
                if installed.as_ref() != Some(&current) {
                    setup.replacement = Some(current);
                }
                Ok((channel, None))
            }
            (Err(error), _) if policy == LaunchPolicy::RunningOnly => Err(error),
            (Err(error), None) => Err(error),
            (Err(error), Some(previous)) => {
                tracing::warn!(
                    %distro, error = &error as &dyn std::error::Error,
                    version = storage.version.as_str(),
                    fallback = previous.version.as_str(), "the new WSL runtime did not start"
                );
                let reason = if error.kind() == io::ErrorKind::TimedOut {
                    "The new version did not start in time.".to_owned()
                } else {
                    error
                        .to_string()
                        .replace('\0', "�")
                        .chars()
                        .take(DAEMON_STATUS_TEXT_MAX_LEN)
                        .collect()
                };
                let rollback = DaemonWslRollback {
                    attempted: storage.version.clone(),
                    restored: previous.version.clone(),
                    reason: BoundedText::new(reason).unwrap_or_else(|| {
                        BoundedText::new("The new version did not start.".to_owned())
                            .expect("the fallback text fits the status")
                    }),
                };
                // Never start an unverified path just because its name came from the store.
                timeout(
                    READY_DEADLINE,
                    script(
                        target,
                        INSTALL,
                        &[
                            &runtime_folder(previous),
                            "",
                            previous.digest.as_str(),
                            profile.library.as_str(),
                        ],
                    ),
                )
                .await??;
                let (child, executable) = start(target, previous).await?;
                let channel = handshake(
                    child,
                    executable,
                    previous.version.clone(),
                    Arc::clone(&marker),
                )
                .await?;
                timeout(READY_DEADLINE, select(target, previous, None, setup)).await??;
                Ok((channel, Some(rollback)))
            }
        }
    }
    .await;
    if let Some(mut marker) = Arc::into_inner(marker) {
        marker.close()?;
    }
    result
}

fn runtime_folder(runtime: &InstalledRuntime) -> String {
    format!(
        "{}/runtime/sha256-{}",
        data_path(&runtime.home),
        runtime.digest.as_str()
    )
}

async fn start(target: Target<'_>, runtime: &InstalledRuntime) -> io::Result<(PipeChild, String)> {
    let binary = format!("{}/bin/sidekicks-daemon", runtime_folder(runtime));
    let mut start = command(&[
        "--cd",
        login_home(&runtime.home),
        "--distribution",
        target.distro,
        "--exec",
        &binary,
        SERVER_MODE,
    ]);
    start.env("WSL_UTF8", "1");
    Ok((timeout(READY_DEADLINE, target.spawn(start)).await??, binary))
}

async fn select(
    target: Target<'_>,
    current: &InstalledRuntime,
    previous: Option<&InstalledRuntime>,
    setup: &mut PendingSetup,
) -> io::Result<()> {
    let folder = runtime_folder(current);
    let previous = previous.map(runtime_folder);
    let mut parameters = vec![login_home(&current.home), folder.as_str()];
    if let Some(previous) = previous.as_deref() {
        parameters.push(previous);
    }
    let child = script_child(target, &parameters, false).await?;
    let command = setup.command.insert(PendingScript::new(child));
    command
        .exchange(SELECT.replace("\r\n", "\n").as_bytes(), b"selected")
        .await?;
    if let Some(mount) = &mut setup.mount {
        mount.exchange(b"keep\n", b"kept").await?;
    }
    Ok(())
}

async fn private_source(data: &Path, is_isolated: bool) -> io::Result<Source> {
    let data = data.to_owned();
    tokio::task::spawn_blocking(move || {
        check_isolated_path(&data)?;
        let drive = data.ancestors().last().ok_or(io::ErrorKind::InvalidInput)?;
        let relative = data.strip_prefix(drive).map_err(invalid_data)?;
        let parents = hold_parents(drive, &relative.join(MARKER_PREFIX), false)?;
        check_private_run_folder(&data).map_err(io::Error::other)?;
        let identity = crate::entry_identity(&data)?.identity;
        let path = real_path(&data)?
            .into_os_string()
            .into_string()
            .map_err(|_path| invalid_data("the data folder has no Unicode name"))?;
        let mut hash = Sha256::new();
        hash.update(read_user_sid_text()?.as_bytes());
        hash.update([0]);
        hash.update(path.as_bytes());
        hash.update(identity.volume.to_le_bytes());
        hash.update(identity.file.to_le_bytes());
        let owner = base16ct::lower::encode_string(&hash.finalize());
        let isolated = if is_isolated {
            format!("{ISOLATED_HOME_PREFIX}{}", &owner[..ISOLATED_ID_LENGTH])
        } else {
            String::new()
        };
        Ok(Source {
            parents: Arc::new(parents),
            path,
            owner,
            isolated,
        })
    })
    .await
    .map_err(io::Error::other)?
}

async fn script(target: Target<'_>, program: &str, parameters: &[&str]) -> io::Result<String> {
    let child = script_child(target, parameters, false).await?;
    let program = program.replace("\r\n", "\n");
    let (status, bytes) = capture_input(child, program.as_bytes()).await?;
    if !status.success() {
        return completed(status, decode(&bytes));
    }
    String::from_utf8(bytes).map_err(invalid_data)
}

// The script travels through stdin. Only the fixed interpreter and positional arguments
// pass through Windows command-line quoting, including paths with spaces or shell syntax.
async fn script_child(
    target: Target<'_>,
    parameters: &[&str],
    root: bool,
) -> io::Result<PipeChild> {
    let mut arguments = vec!["--cd", "/", "--distribution", target.distro];
    if root {
        arguments.extend(["--user", "root"]);
    }
    arguments.extend(["--exec", "/bin/sh", "-s", "--"]);
    arguments.extend_from_slice(parameters);
    target.spawn(command(&arguments)).await
}

async fn prepare(target: Target<'_>, source: &Source, previous_home: &str) -> io::Result<Profile> {
    let output = script(
        target,
        PREPARE,
        &[
            &source.isolated,
            DAEMON_DATA_FOLDER_NAME,
            MOUNT_FOLDER,
            &source.owner,
            BACKUP_DATABASE_FILE_NAME,
            BACKUP_DEFAULT_FOLDER_NAME,
            previous_home,
            GUEST_HOME_SUFFIX,
        ],
    )
    .await?;
    parse_profile(&output, &source.isolated)
}

fn parse_profile(output: &str, isolated: &str) -> io::Result<Profile> {
    let mut parts = output.split('\0');
    let mut next = || {
        parts
            .next()
            .ok_or_else(|| invalid_data("incomplete WSL profile"))
    };
    let home = next()?.to_owned();
    let user = next()?.parse().map_err(invalid_data)?;
    let group = next()?.parse().map_err(invalid_data)?;
    let library = match next()? {
        "glibc" => RuntimeLibrary::Glibc,
        "musl" => RuntimeLibrary::Musl,
        _ => return Err(invalid_data("invalid WSL library")),
    };
    let mounted = match next()? {
        "yes" => true,
        "no" => false,
        _ => return Err(invalid_data("invalid WSL mount status")),
    };
    if parts.next() != Some("")
        || parts.next().is_some()
        || !home.starts_with('/')
        || home.ends_with('/')
        || home.contains("//")
        || home.contains('\\')
        || home.chars().any(char::is_control)
        || (!isolated.is_empty() && isolated != home)
        || (isolated.is_empty() && crate::wsl::is_isolated_home(Path::new(login_home(&home))))
        || home.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(invalid_data("invalid WSL profile"));
    }
    Ok(Profile {
        home,
        user,
        group,
        library,
        mounted,
    })
}

impl MountChallenge {
    fn close(&mut self) -> io::Result<()> {
        let Some(writer) = self.file.take() else {
            return Ok(());
        };
        // DrvFS readers need not share DELETE. Pin the same file for metadata
        // before releasing the writer, then take DELETE only for that entry.
        let original = crate::windows::entry_identity::open_entry(&self.path)?;
        if crate::open_file_identity(&writer)? != crate::open_file_identity(&original)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        drop(writer);
        let folder = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        self.parent
            .remove_regular_file_while(folder, Path::new(self.name()?), &original, || Ok(true))
            .map(drop)
    }
}

impl Drop for MountChallenge {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "the WSL mount check file could not be removed"
            );
        }
    }
}

async fn mount_private(
    target: Target<'_>,
    source: &Source,
    profile: &Profile,
    mount: &str,
    request: Mount<'_>,
) -> io::Result<MountChallenge> {
    let (action, removal_key) = match &request {
        Mount::Verify => ("verify", ""),
        Mount::Create(_) => ("mount", ""),
        Mount::Remove(key) => ("unmount", *key),
    };
    let data = PathBuf::from(&source.path);
    let parents = Arc::clone(&source.parents);
    let marker = tokio::task::spawn_blocking(move || {
        // Retain the verified path even if cancellation races this worker.
        let _parents = parents;
        let parent = HeldFolder::open(&data)?;
        let random = getrandom::u64().map_err(io::Error::other)?;
        let path = data.join(format!("{MARKER_PREFIX}{random:016x}"));
        let file = std::fs::File::options()
            .create_new(true)
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        Ok::<_, io::Error>(MountChallenge {
            file: Some(file),
            path,
            parent,
        })
    })
    .await
    .map_err(io::Error::other)??;
    let name = marker.name()?;
    let uid = profile.user.to_string();
    let gid = profile.group.to_string();
    let child = timeout(
        READY_DEADLINE,
        script_child(
            target,
            &[
                &source.path,
                mount,
                &uid,
                &gid,
                name,
                action,
                &source.owner,
                removal_key,
            ],
            action != "verify",
        ),
    )
    .await??;
    let script = MOUNT.replace("\r\n", "\n");
    if let Mount::Create(setup) = request {
        setup.parents = Some(Arc::clone(&source.parents));
        let pending = setup.mount.insert(PendingScript::new(child));
        timeout(READY_DEADLINE, pending.exchange(script.as_bytes(), &[0])).await??;
    } else {
        let (status, bytes) =
            timeout(READY_DEADLINE, capture_input(child, script.as_bytes())).await??;
        completed(status, decode(&bytes))?;
    }
    Ok(marker)
}

impl PendingScript {
    fn new(child: PipeChild) -> Self {
        Self {
            child,
            prefix: Vec::new(),
        }
    }

    // Keep a diagnostic intact when wsl.exe returns an error in place of
    // a handshake, even if cancellation interrupts this read.
    async fn exchange(&mut self, input: &[u8], reply: &[u8]) -> io::Result<()> {
        self.child.writer.write_all(input).await?;
        for byte in reply {
            let received = self.child.reader.read_u8().await?;
            self.prefix.push(received);
            if received != *byte {
                return Err(invalid_data("Unexpected WSL setup response."));
            }
        }
        self.prefix.clear();
        Ok(())
    }
}

impl PendingSetup {
    // Both children must receive the decision even if one fails. A closing
    // launch sends EOF before waiting, keeping the Windows jobs and the
    // verified data path alive until the scripts have run their EXIT handlers.
    pub(in crate::wsl) async fn finish(self, accepted: bool) -> io::Result<Option<io::Error>> {
        let drain = |script: Option<PendingScript>| async move {
            let Some(PendingScript { child, mut prefix }) = script else {
                return Ok(None);
            };
            let input: &[u8] = if accepted { b"commit\n" } else { b"" };
            let (status, bytes) = timeout(READY_DEADLINE, capture_input(child, input)).await??;
            prefix.extend(bytes);
            if !accepted && let Some(message) = prefix.strip_suffix(b"\nwithdrawn") {
                // The script refused setup but positively confirmed rollback.
                // Preserve the diagnostic without blocking a later shutdown.
                return Ok(completed(status, decode(message)).err());
            }
            let reply = completed(status, decode(&prefix))?;
            if !accepted {
                return Err(invalid_data("The WSL setup did not confirm cleanup."));
            }
            if reply != "done" {
                return Err(invalid_data(
                    "The accepted WSL setup did not confirm completion.",
                ));
            }
            Ok::<_, io::Error>(None)
        };
        let (mount, command) = tokio::join!(drain(self.mount), drain(self.command));
        drop(self.parents);
        match (mount, command) {
            (Err(mount), Err(command)) => Err(io::Error::other(format!("{mount}. {command}"))),
            (mount, command) => Ok(mount?.or(command?)),
        }
    }
}

pub(in crate::wsl) async fn remove_storage(
    spawner: &Spawner,
    place: &WslPlace,
    home: &str,
    data: &Path,
    held: &HeldFolder,
    is_isolated: bool,
    action: StorageRemoval<'_>,
) -> io::Result<()> {
    let distro = place.distro.as_str();
    if !valid_name(distro) {
        return Err(invalid_data(
            "invalid distribution in the installation record",
        ));
    }
    let target = Target {
        spawner,
        distro,
        policy: LaunchPolicy::AllowBoot,
        purpose: Purpose::Cleanup,
    };
    let source = private_source(data, is_isolated).await?;
    // The Windows path is now pinned through the end of the guest operation.
    held.require_named_entry(data)?;
    let args = [
        source.isolated.as_str(),
        DAEMON_DATA_FOLDER_NAME,
        MOUNT_FOLDER,
        &source.owner,
        home,
        match action {
            StorageRemoval::Uninstall => "uninstall",
            StorageRemoval::Erase { .. } => "erase",
        },
        BACKUP_DATABASE_FILE_NAME,
        BACKUP_DEFAULT_FOLDER_NAME,
        GUEST_HOME_SUFFIX,
    ];
    let mut removal = args.to_vec();
    removal.push("select");
    if let StorageRemoval::Erase {
        folders,
        backup_lock,
        workspaces,
    } = action
    {
        removal.push(backup_lock);
        removal.push(workspaces);
        removal.extend(folders.iter().map(String::as_str));
        removal.push("private");
    }
    let output = timeout(COLD_DEADLINE, script(target, REMOVE, &removal)).await??;
    held.require_named_entry(data)?;
    if output == "absent" {
        return Ok(());
    }
    let (key, profile) = output
        .split_once('\0')
        .filter(|(key, _)| {
            !key.is_empty()
                && key.len() <= 4096
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b':' | b','))
        })
        .ok_or_else(|| invalid_data("invalid WSL storage identity"))?;
    let profile = parse_profile(profile, &source.isolated)?;
    if profile.home != home {
        return Err(invalid_data("the WSL installation changed owners"));
    }
    if profile.mounted {
        let mount = format!("{}/{MOUNT_FOLDER}", data_path(home));
        mount_private(target, &source, &profile, &mount, Mount::Remove(key))
            .await?
            .close()?;
    }
    removal[args.len()] = key;
    held.require_named_entry(data)?;
    timeout(COLD_DEADLINE, script(target, REMOVE, &removal)).await??;
    held.require_named_entry(data)
}

async fn install(
    target: Target<'_>,
    archive: &RuntimeArchive,
    folder: &str,
    library: &str,
) -> io::Result<()> {
    let path = archive
        .path
        .to_str()
        .ok_or_else(|| invalid_data("invalid runtime archive path"))?;
    let result = script(
        target,
        INSTALL,
        &[folder, path, archive.digest.as_str(), library],
    )
    .await?;
    if result.is_empty() {
        return Ok(());
    }
    // A distribution with drive mounts disabled cannot see the bundle through wslpath.
    let temporary = result
        .strip_prefix("copy:")
        .filter(|path| {
            path.strip_prefix(folder)
                .and_then(|suffix| suffix.strip_prefix(".stage."))
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
        })
        .ok_or_else(|| invalid_data(result.clone()))?;
    let linux_path = format!("{temporary}/bundle.tar.gz");
    let output = DistributionPath {
        distro: target.distro.to_owned(),
        linux_path: linux_path.clone(),
    }
    .windows_path();
    if let Err(error) = copy_bundle(target, &archive.path, &output).await {
        if let Some(folder) = output.parent()
            && let Err(cleanup) = target
                .on_share(folder, |path| std::fs::remove_dir(path))
                .await
        {
            tracing::warn!(
                error = &cleanup as &dyn std::error::Error,
                "the WSL runtime staging folder could not be removed"
            );
        }
        return Err(error);
    }
    script(
        target,
        INSTALL,
        &[
            folder,
            &linux_path,
            archive.digest.as_str(),
            library,
            temporary,
        ],
    )
    .await?;
    Ok(())
}

impl Target<'_> {
    async fn spawn(self, command: std::process::Command) -> io::Result<PipeChild> {
        self.purpose.admit(self.spawner)?;
        let pending = prepare_command(self.spawner, command).await?;
        self.check().await?;
        pending.resume()
    }

    // Queue the file operation before rechecking, so a stale status never
    // survives a wait for a blocking worker. A cancelled task cannot start it.
    async fn on_share<T: Send + 'static>(
        self,
        path: &Path,
        work: fn(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        let path = path.to_owned();
        let spawner = self.spawner.clone();
        let distro = self.distro.to_owned();
        let policy = self.policy;
        let purpose = self.purpose;
        let cancelled = tokio_util::sync::CancellationToken::new();
        let _cancel = cancelled.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            let target = Target {
                spawner: &spawner,
                distro: &distro,
                policy,
                purpose,
            };
            tokio::runtime::Handle::current().block_on(async {
                tokio::select! {
                    biased;
                    () = cancelled.cancelled() => Err(io::ErrorKind::Interrupted.into()),
                    checked = target.check() => checked,
                }
            })?;
            if cancelled.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            work(&path)
        })
        .await?
    }

    // WSL lists and launches in separate operations. Recheck inside the launch
    // lock before each command and access through the distribution's share.
    async fn check(self) -> io::Result<()> {
        if self.policy == LaunchPolicy::RunningOnly
            && !super::is_running(self.spawner, self.distro, self.purpose).await?
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                DistributionStopped,
            ));
        }
        self.purpose.admit(self.spawner)
    }
}

async fn copy_bundle(target: Target<'_>, input: &Path, output: &Path) -> io::Result<()> {
    let mut input = fs::File::open(input).await?;
    let file = target
        .on_share(output, |path| {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)
        })
        .await?;
    let mut destination = fs::File::from_std(file);
    let result = async {
        tokio::io::copy(&mut input, &mut destination).await?;
        destination.sync_all().await
    }
    .await;
    drop(destination);
    if result.is_err()
        && let Err(cleanup) = target
            .on_share(output, |path| std::fs::remove_file(path))
            .await
        && cleanup.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            error = &cleanup as &dyn std::error::Error,
            "the interrupted WSL runtime copy could not be removed"
        );
    }
    result
}
