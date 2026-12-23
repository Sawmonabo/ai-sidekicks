//! Stages the bundled Linux runtime by digest. Paths travel as positional arguments to fixed
//! programs. Only the private drive mount runs as root and it runs no installed runtime code.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::daemon::backup::{BACKUP_DATABASE_FILE_NAME, BACKUP_DEFAULT_FOLDER_NAME};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::status::{DAEMON_STATUS_TEXT_MAX_LEN, DaemonWslRollback};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::release_manifest::{ReleaseVersion, Sha256Hex};
use sidekicks_contracts::wire::text::BoundedText;
use tokio::fs;
use tokio::io::AsyncReadExt as _;
use tokio::time::timeout;

use super::{capture_input, command, completed, decode, spawn, valid_name};
use crate::windows::file_system::hold_parents;
use crate::windows::process_user::read_user_sid_text;
use crate::windows::run_folder::check_isolated_path;
use crate::wsl::{
    Distribution, DistributionPath, GUEST_HOME_SUFFIX, ISOLATED_HOME_PREFIX, ISOLATED_ID_LENGTH,
    InstalledRuntime, MOUNT_FOLDER, READY_DEADLINE, RuntimeConfig, SERVER_MODE, StorageRemoval,
    data_path, invalid_data, login_home,
};
use crate::{PipeChild, Spawner, check_private_run_folder, real_path};

const MARKER_PREFIX: &str = ".wsl-mount-";
const COLD_DEADLINE: Duration = Duration::from_secs(60);
const PREPARE: &str = concat!(include_str!("paths.sh"), include_str!("prepare.sh"));
const REMOVE: &str = concat!(include_str!("paths.sh"), include_str!("remove.sh"));
const MOUNT: &str = include_str!("mount.sh");
const INSTALL: &str = concat!(include_str!("paths.sh"), include_str!("install.sh"));
const SELECT: &str = concat!(include_str!("paths.sh"), include_str!("select.sh"));

struct Archive {
    path: PathBuf,
    digest: Sha256Hex,
}

struct Source {
    // The mount and its proof must name the same private folder the access check saw.
    _parents: Vec<std::fs::File>,
    path: String,
    owner: String,
    isolated: String,
}

struct Profile {
    home: String,
    user: u32,
    group: u32,
    library: String,
    mounted: bool,
}

pub(in crate::wsl) async fn launch<T, F>(
    spawner: &Spawner,
    distribution: &Distribution,
    storage: &RuntimeConfig,
    handshake: impl Fn(PipeChild, String, ReleaseVersion) -> F,
) -> io::Result<(T, Option<DaemonWslRollback>)>
where
    F: Future<Output = io::Result<T>>,
{
    let place = &distribution.place;
    let distro = place.distro.as_str();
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
    let profile = timeout(bound, prepare(spawner, distro, &source, previous_home)).await??;
    let mount = format!("{}/{MOUNT_FOLDER}", data_path(&profile.home));
    let action = if profile.mounted { "verify" } else { "mount" };
    mount_private(spawner, distro, &source, &profile, &mount, action).await?;
    // Digest folders are immutable. Keep the last working record through every failed step,
    // including cancellation while the distribution starts.
    let archive = archive(&profile.library).await;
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
            install(spawner, distro, &archive, &folder, &profile.library),
        )
        .await??;
        let (child, executable) = start(spawner, distro, &current).await?;
        let channel = handshake(child, executable, current.version.clone()).await?;
        Ok::<_, io::Error>((channel, current))
    }
    .await;
    match (attempt, previous) {
        (Ok((channel, current)), previous) => {
            timeout(READY_DEADLINE, select(spawner, distro, &current, previous)).await??;
            if installed.as_ref() != Some(&current) {
                storage.store.record(place.clone(), current).await?;
            }
            Ok((channel, None))
        }
        (Err(error), None) => Err(error),
        (Err(error), Some(previous)) => {
            tracing::warn!(
                %distro, error = &error as &dyn std::error::Error, version = storage.version.as_str(),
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
                    spawner,
                    distro,
                    INSTALL,
                    &[
                        &runtime_folder(previous),
                        "",
                        previous.digest.as_str(),
                        &profile.library,
                    ],
                ),
            )
            .await??;
            let (child, executable) = start(spawner, distro, previous).await?;
            let channel = handshake(child, executable, previous.version.clone()).await?;
            timeout(READY_DEADLINE, select(spawner, distro, previous, None)).await??;
            Ok((channel, Some(rollback)))
        }
    }
}

fn runtime_folder(runtime: &InstalledRuntime) -> String {
    format!(
        "{}/runtime/sha256-{}",
        data_path(&runtime.home),
        runtime.digest.as_str()
    )
}

async fn start(
    spawner: &Spawner,
    distro: &str,
    runtime: &InstalledRuntime,
) -> io::Result<(PipeChild, String)> {
    let binary = format!("{}/bin/sidekicks-daemon", runtime_folder(runtime));
    let mut start = command(&[
        "--cd",
        login_home(&runtime.home),
        "--distribution",
        distro,
        "--exec",
        &binary,
        SERVER_MODE,
    ]);
    start.env("WSL_UTF8", "1");
    Ok((
        timeout(READY_DEADLINE, spawn(spawner, start)).await??,
        binary,
    ))
}

async fn select(
    spawner: &Spawner,
    distro: &str,
    current: &InstalledRuntime,
    previous: Option<&InstalledRuntime>,
) -> io::Result<()> {
    let folder = runtime_folder(current);
    let previous = previous.map(runtime_folder);
    let mut parameters = vec![login_home(&current.home), folder.as_str()];
    if let Some(previous) = previous.as_deref() {
        parameters.push(previous);
    }
    script(spawner, distro, SELECT, &parameters).await?;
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
            _parents: parents,
            path,
            owner,
            isolated,
        })
    })
    .await
    .map_err(io::Error::other)?
}

async fn script(
    spawner: &Spawner,
    distro: &str,
    program: &str,
    parameters: &[&str],
) -> io::Result<String> {
    run_script(spawner, distro, program, parameters, false).await
}

// The script travels through stdin. Only the fixed interpreter and positional arguments
// pass through Windows command-line quoting, including paths with spaces or shell syntax.
async fn run_script(
    spawner: &Spawner,
    distro: &str,
    program: &str,
    parameters: &[&str],
    root: bool,
) -> io::Result<String> {
    let program = program.replace("\r\n", "\n");
    let mut arguments = vec!["--cd", "/", "--distribution", distro];
    if root {
        arguments.extend(["--user", "root"]);
    }
    arguments.extend(["--exec", "/bin/sh", "-s", "--"]);
    arguments.extend_from_slice(parameters);
    let (status, bytes) = capture_input(spawner, &arguments, program.as_bytes()).await?;
    if !status.success() {
        return completed(status, decode(&bytes));
    }
    String::from_utf8(bytes).map_err(invalid_data)
}

async fn prepare(
    spawner: &Spawner,
    distro: &str,
    source: &Source,
    previous_home: &str,
) -> io::Result<Profile> {
    let output = script(
        spawner,
        distro,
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
    let library = next()?.to_owned();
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
        || !matches!(library.as_str(), "musl" | "glibc")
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

async fn mount_private(
    spawner: &Spawner,
    distro: &str,
    source: &Source,
    profile: &Profile,
    mount: &str,
    action: &str,
) -> io::Result<()> {
    let data = PathBuf::from(&source.path);
    let marker = tokio::task::spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(MARKER_PREFIX)
            .tempfile_in(data)
    })
    .await
    .map_err(io::Error::other)??;
    let name = marker
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_data("invalid mount check name"))?;
    let uid = profile.user.to_string();
    let gid = profile.group.to_string();
    timeout(
        READY_DEADLINE,
        run_script(
            spawner,
            distro,
            MOUNT,
            &[&source.path, mount, &uid, &gid, name, action, &source.owner],
            action != "verify",
        ),
    )
    .await??;
    marker.close()
}

pub(in crate::wsl) async fn remove_storage(
    spawner: &Spawner,
    place: &WslPlace,
    home: &str,
    data: &Path,
    is_isolated: bool,
    action: StorageRemoval<'_>,
) -> io::Result<()> {
    let distro = place.distro.as_str();
    if !valid_name(distro) {
        return Err(invalid_data(
            "invalid distribution in the installation record",
        ));
    }
    let source = private_source(data, is_isolated).await?;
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
    let output = timeout(COLD_DEADLINE, script(spawner, distro, REMOVE, &args)).await??;
    if output == "absent" {
        return Ok(());
    }
    let profile = parse_profile(&output, &source.isolated)?;
    if profile.home != home {
        return Err(invalid_data("the WSL installation changed owners"));
    }
    if profile.mounted {
        let target = format!("{}/{MOUNT_FOLDER}", data_path(home));
        mount_private(spawner, distro, &source, &profile, &target, "unmount").await?;
    }
    let mut removal = args.to_vec();
    removal.push("remove");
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
    timeout(COLD_DEADLINE, script(spawner, distro, REMOVE, &removal)).await??;
    Ok(())
}

async fn archive(library: &str) -> io::Result<Archive> {
    let executable = tokio::task::spawn_blocking(|| real_path(&std::env::current_exe()?))
        .await
        .map_err(io::Error::other)??;
    let folder = executable
        .parent()
        .ok_or_else(|| invalid_data("no daemon program folder"))?;
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no WSL runtime for this system",
            ));
        }
    };
    let name = format!("linux-{architecture}-{library}.tar.gz");
    let digest_file = fs::File::open(folder.join(format!("{name}.sha256"))).await?;
    let mut text = String::new();
    digest_file.take(1024).read_to_string(&mut text).await?;
    let digest = text
        .strip_suffix(&format!("  {name}\n"))
        .ok_or_else(|| invalid_data("the WSL archive checksum names another file"))?;
    Ok(Archive {
        path: folder.join(name),
        digest: Sha256Hex::new(digest.to_owned())
            .ok_or_else(|| invalid_data("the WSL archive has an invalid checksum"))?,
    })
}

async fn install(
    spawner: &Spawner,
    distro: &str,
    archive: &Archive,
    folder: &str,
    library: &str,
) -> io::Result<()> {
    let path = archive
        .path
        .to_str()
        .ok_or_else(|| invalid_data("invalid runtime archive path"))?;
    let result = script(
        spawner,
        distro,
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
        distro: distro.to_owned(),
        linux_path: linux_path.clone(),
    }
    .windows_path();
    if let Err(error) = copy_bundle(&archive.path, &output).await {
        if let Some(folder) = output.parent()
            && let Err(cleanup) = fs::remove_dir(folder).await
        {
            tracing::warn!(
                error = &cleanup as &dyn std::error::Error,
                "the WSL runtime staging folder could not be removed"
            );
        }
        return Err(error);
    }
    script(
        spawner,
        distro,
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

async fn copy_bundle(input: &Path, output: &Path) -> io::Result<()> {
    let mut input = fs::File::open(input).await?;
    let mut destination = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output)
        .await?;
    let result = async {
        tokio::io::copy(&mut input, &mut destination).await?;
        destination.sync_all().await
    }
    .await;
    drop(destination);
    if result.is_err()
        && let Err(cleanup) = fs::remove_file(output).await
        && cleanup.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            error = &cleanup as &dyn std::error::Error,
            "the interrupted WSL runtime copy could not be removed"
        );
    }
    result
}
