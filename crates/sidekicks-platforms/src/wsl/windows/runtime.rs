//! Stages the bundled Linux runtime by digest. Paths travel as positional arguments to fixed
//! programs. Only the private drive mount runs as root and it runs no installed runtime code.

use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::release_manifest::Sha256Hex;
use tokio::fs;
use tokio::io::AsyncReadExt as _;

use super::{capture, command, completed, decode, spawn};
use crate::windows::run_folder::check_isolated_path;
use crate::wsl::{
    Distribution, DistributionPath, InstalledRuntime, MOUNT_FOLDER, RuntimeConfig, SERVER_MODE,
    invalid_data,
};
use crate::{PipeChild, Spawner, check_private_run_folder, real_path};

const PREPARE: &str = include_str!("prepare.sh");
const MOUNT: &str = include_str!("mount.sh");
const INSTALL: &str = concat!(include_str!("paths.sh"), include_str!("install.sh"));
const SELECT: &str = concat!(include_str!("paths.sh"), include_str!("select.sh"));

struct Archive {
    path: PathBuf,
    digest: Sha256Hex,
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
    handshake: impl Fn(PipeChild, String) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let distro = distribution.place.distro.as_str();
    let source = private_source(storage).await?;
    let isolated = if storage.is_isolated {
        let identity = crate::entry_identity(&storage.data)?.identity;
        let mut hash = Sha256::new();
        hash.update(source.as_bytes());
        hash.update(identity.volume.to_le_bytes());
        hash.update(identity.file.to_le_bytes());
        let id = base16ct::lower::encode_string(&hash.finalize()[..16]);
        format!("/tmp/sidekicks-{id}")
    } else {
        String::new()
    };
    let profile = prepare(spawner, distro, &isolated).await?;
    let archive = archive(&profile.library).await?;
    let data = format!("{}/{DAEMON_DATA_FOLDER_NAME}", profile.home);
    let mount = format!("{data}/{MOUNT_FOLDER}");
    mount_private(spawner, distro, &source, &profile, &mount).await?;
    let installed = storage.store.installed(distribution.place.clone()).await?;
    let current = InstalledRuntime {
        version: storage.version.clone(),
        digest: archive.digest.clone(),
        home: profile.home.clone(),
    };
    let replacing = installed.as_ref() != Some(&current);
    if replacing && installed.is_some() {
        storage
            .store
            .record(distribution.place.clone(), None)
            .await?;
    }
    let previous = installed.filter(|old| old.home == current.home && old.digest != current.digest);
    let attempt = async {
        let folder = runtime_folder(&current);
        install(spawner, distro, &archive, &folder, &profile.library).await?;
        let (child, executable) = start(spawner, distro, &current).await?;
        let channel = handshake(child, executable).await?;
        select(spawner, distro, &current, previous.as_ref()).await?;
        Ok::<_, io::Error>(channel)
    }
    .await;
    let (channel, ready) = match (attempt, previous) {
        (Ok(channel), _) => (channel, current),
        (Err(error), None) => return Err(error),
        (Err(error), Some(previous)) => {
            tracing::warn!(
                %distro, %error, version = current.version.as_str(),
                fallback = previous.version.as_str(), "the new WSL runtime did not start"
            );
            let (child, executable) = start(spawner, distro, &previous).await?;
            let channel = handshake(child, executable).await?;
            select(spawner, distro, &previous, Some(&current)).await?;
            (channel, previous)
        }
    };
    if replacing {
        storage
            .store
            .record(distribution.place.clone(), Some(ready))
            .await?;
    }
    Ok(channel)
}

fn runtime_folder(runtime: &InstalledRuntime) -> String {
    format!(
        "{}/{DAEMON_DATA_FOLDER_NAME}/runtime/sha256-{}",
        runtime.home,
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
        &runtime.home,
        "--distribution",
        distro,
        "--exec",
        &binary,
        SERVER_MODE,
    ]);
    start.env("WSL_UTF8", "1");
    Ok((spawn(spawner, start).await?, binary))
}

async fn select(
    spawner: &Spawner,
    distro: &str,
    current: &InstalledRuntime,
    previous: Option<&InstalledRuntime>,
) -> io::Result<()> {
    let folder = runtime_folder(current);
    let previous = previous.map(runtime_folder).unwrap_or_default();
    script(
        spawner,
        distro,
        SELECT,
        &[&current.home, &folder, &previous],
    )
    .await?;
    Ok(())
}

async fn private_source(storage: &RuntimeConfig) -> io::Result<String> {
    let data = storage.data.clone();
    tokio::task::spawn_blocking(move || {
        check_isolated_path(&data)?;
        check_private_run_folder(&data).map_err(io::Error::other)?;
        real_path(&data)?
            .into_os_string()
            .into_string()
            .map_err(|_path| invalid_data("the data folder has no Unicode name"))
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
    let program = program.replace("\r\n", "\n");
    let mut arguments = vec![
        "--cd",
        "~",
        "--distribution",
        distro,
        "--exec",
        "/bin/sh",
        "-c",
        &program,
        "sh",
    ];
    arguments.extend_from_slice(parameters);
    let (status, bytes) = capture(spawner, &arguments).await?;
    if !status.success() {
        return completed(status, decode(&bytes));
    }
    String::from_utf8(bytes).map_err(invalid_data)
}

async fn prepare(spawner: &Spawner, distro: &str, isolated: &str) -> io::Result<Profile> {
    let output = script(
        spawner,
        distro,
        PREPARE,
        &[isolated, DAEMON_DATA_FOLDER_NAME, MOUNT_FOLDER],
    )
    .await?;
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
    let mounted = next()? == "yes";
    if !home.starts_with('/')
        || home.contains(['\\', '\n', '\r'])
        || (!isolated.is_empty() && isolated != home)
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
    source: &str,
    profile: &Profile,
    mount: &str,
) -> io::Result<()> {
    let data = PathBuf::from(source);
    let marker = tokio::task::spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(".wsl-mount-")
            .tempfile_in(data)
    })
    .await
    .map_err(io::Error::other)??;
    let name = marker
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_data("invalid mount check name"))?;
    let script = MOUNT.replace("\r\n", "\n");
    let mut arguments = vec!["--cd", "/", "--distribution", distro];
    if !profile.mounted {
        arguments.extend(["--user", "root"]);
    }
    let uid = profile.user.to_string();
    let gid = profile.group.to_string();
    let action = if profile.mounted { "verify" } else { "mount" };
    arguments.extend([
        "--exec", "/bin/sh", "-c", &script, "sh", source, mount, &uid, &gid, name, action,
    ]);
    let (status, bytes) = capture(spawner, &arguments).await?;
    completed(status, decode(&bytes))?;
    marker.close()
}

async fn archive(library: &str) -> io::Result<Archive> {
    let executable = std::env::current_exe()?;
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
    let digest = text.split_whitespace().next().unwrap_or_default();
    Ok(Archive {
        path: folder.join(name),
        digest: Sha256Hex::new(digest.to_ascii_lowercase()).map_err(invalid_data)?,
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
        // The distribution reserved the empty directory for this attempt alone.
        if let Err(cleanup) = fs::remove_file(&output).await
            && cleanup.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%cleanup, "the interrupted WSL runtime copy could not be removed");
        }
        if let Some(folder) = output.parent()
            && let Err(cleanup) = fs::remove_dir(folder).await
        {
            tracing::warn!(%cleanup, "the WSL runtime staging folder could not be removed");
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
    let mut output = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output)
        .await?;
    tokio::io::copy(&mut input, &mut output).await?;
    output.sync_all().await
}
