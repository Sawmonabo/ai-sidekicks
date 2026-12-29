//! The Windows program alongside the running daemon, used from a distribution whose server
//! has stopped, and for service commands through the installed guest CLI. Guest path
//! translation uses the running distribution's mount table.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use tokio::process::Command;

use crate::{ChildTreeOutput, DaemonRunFolder, PathRules};

impl DaemonRunFolder {
    /// The Windows program path published for in-distribution clients. Fail if the
    /// running program cannot be resolved or the CLI path is not text.
    pub fn bridge_program() -> io::Result<Option<String>> {
        #[cfg(windows)]
        {
            let program =
                crate::real_path(&std::env::current_exe()?)?.with_file_name("sidekicks.exe");
            let program = program
                .into_os_string()
                .into_string()
                .map_err(|_path| io::Error::other("the Windows CLI path is not text"))?;
            Ok(Some(program))
        }
        #[cfg(not(windows))]
        Ok(None)
    }
}

/// The distribution cannot reach the Windows CLI through its terminal.
#[derive(Debug, thiserror::Error)]
#[error(
    "This terminal cannot start Windows programs, so sidekicks cannot do this from here. \
     Run it from a Windows terminal, or turn WSL interop back on."
)]
pub struct InteropDisabled;

/// The CLI installed in a distribution by Windows. An isolated installation
/// can reach its own gateway but cannot run the account's Windows CLI.
#[derive(Clone, Copy)]
pub struct GuestCli {
    isolated: bool,
}

impl GuestCli {
    /// Recognizes the installed program, including a login with no WSL variables.
    /// Fails if this system cannot identify the executable.
    pub fn installed() -> io::Result<Option<Self>> {
        #[cfg(target_os = "linux")]
        if let Some(data) = super::guest::runtime_data(&std::env::current_exe()?) {
            let home = data
                .parent()
                .ok_or_else(|| io::Error::other("no WSL service home"))?;
            return Ok(Some(Self {
                isolated: super::guest::is_isolated_home(home),
            }));
        }
        Ok(None)
    }

    /// Prepare the Windows CLI without launching the person's command. Fails if
    /// the service is isolated, interop is off or discovery fails or times out.
    pub async fn host_cli(self) -> io::Result<HostCli> {
        if self.isolated {
            return Err(io::Error::other(
                "An isolated terminal cannot use the account's service.",
            ));
        }
        #[cfg(target_os = "linux")]
        return tokio::time::timeout(super::CALL_DEADLINE, host_program())
            .await?
            .map(HostCli);
        #[cfg(not(target_os = "linux"))]
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Translates a distribution path for the service, using WSL's own mounts.
    /// Fails on an invalid path or a failed translation. No Windows program runs.
    pub async fn service_path(self, path: &Path) -> io::Result<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            if path
                .to_str()
                .is_some_and(|name| PathRules::Windows.names_complete_location(name))
            {
                return Ok(path.to_owned());
            }
            let path = path.to_owned();
            tokio::time::timeout(super::CALL_DEADLINE, async {
                let absolute =
                    tokio::task::spawn_blocking(move || std::path::absolute(path)).await??;
                translated_path(&absolute, PathRules::Windows).await
            })
            .await?
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    /// Ask Windows to start this distribution before a first call. Capture the CLI's
    /// failure so a terminal-only bind failure need not spoil a working RPC connection.
    /// Fails when discovery or launch fails or the combined deadline expires.
    pub async fn start_gateway(self) -> io::Result<(HostCli, std::process::Output)> {
        tokio::time::timeout(super::CALL_DEADLINE, async {
            let host = self.host_cli().await?;
            let distribution = std::env::var("WSL_DISTRO_NAME").map_err(io::Error::other)?;
            let output = Command::new(&host.0)
                .args(["daemon", "bridge"])
                .arg(format!("--distribution={distribution}"))
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output()
                .await?;
            Ok((host, output))
        })
        .await?
    }
}

/// The Windows program discovered for this guest invocation.
pub struct HostCli(PathBuf);

impl HostCli {
    /// Replaces the CLI on this terminal, preserving the Windows command's exit.
    /// Only a failed launch returns.
    pub fn run(self, arguments: &[std::ffi::OsString]) -> io::Error {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt as _;

            std::process::Command::new(self.0).args(arguments).exec()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = arguments;
            io::ErrorKind::Unsupported.into()
        }
    }
}

#[cfg(target_os = "linux")]
async fn host_program() -> io::Result<PathBuf> {
    use crate::linux::address_opening::windows_interop_enabled;
    use crate::run_folder::RUN_FOLDER_NAME;

    if std::env::var_os("WSL_DISTRO_NAME").is_none()
        || !tokio::task::spawn_blocking(windows_interop_enabled).await?
    {
        return Err(io::Error::other(InteropDisabled));
    }
    // /u preserves non-ASCII profile names. With /d no command processor AutoRun script runs.
    let output = Command::new("cmd.exe")
        .args(["/d", "/u", "/c", "set", "LOCALAPPDATA"])
        .kill_on_drop(true)
        .output()
        .await?;
    let (words, remainder) = output.stdout.as_chunks::<2>();
    if !output.status.success() || !remainder.is_empty() {
        return Err(io::Error::other(
            "the Windows account folder could not be read",
        ));
    }
    let text = String::from_utf16(
        &words
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>(),
    )
    .map_err(io::Error::other)?;
    let folder = text
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| key.eq_ignore_ascii_case("LOCALAPPDATA").then_some(value))
        .ok_or_else(|| io::Error::other("the Windows account folder is missing"))?;
    let run = translated_path(folder.as_ref(), PathRules::Posix)
        .await?
        .join(RUN_FOLDER_NAME)
        .join("run");
    let program = tokio::task::spawn_blocking(move || {
        match crate::open_regular_file(&run, crate::RunFile::BridgeProgram.name().as_ref())? {
            crate::RegularFileOpen::Opened(file) => io::read_to_string(file),
            crate::RegularFileOpen::Gone => Err(io::ErrorKind::NotFound.into()),
            crate::RegularFileOpen::Link | crate::RegularFileOpen::SpecialFile => Err(
                io::Error::other("the Windows CLI record is not a regular file"),
            ),
        }
    })
    .await??;
    translated_path(program.as_ref(), PathRules::Posix).await
}

#[cfg(target_os = "linux")]
async fn translated_path(path: &Path, target: PathRules) -> io::Result<PathBuf> {
    const FAILURE: &str = "WSL could not translate the path";
    let output = translation_command("wslpath", path, target)
        .kill_on_drop(true)
        .output()
        .await?;
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    check_translation(output.status, FAILURE)?;
    let path = translated_name(text);
    if path.contains(['\r', '\n']) || !target.names_complete_location(path) {
        return Err(io::Error::other(FAILURE));
    }
    Ok(path.into())
}

/// Build the guest service's Windows path lookup without searching its environment.
/// Run it as a bounded child tree and pass the result to [`translated_guest_folder`].
pub fn guest_folder_command(path: &Path) -> Command {
    let mut command = translation_command("/usr/bin/wslpath", path, PathRules::Windows);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Read the Windows spelling of a guest folder. Fail on an unsuccessful exit or invalid UTF-8.
pub fn translated_guest_folder(output: ChildTreeOutput) -> io::Result<String> {
    check_translation(output.status, "WSL could not translate the folder path")?;
    let text = String::from_utf8(output.stdout).map_err(io::Error::other)?;
    Ok(translated_name(&text).to_owned())
}

fn translation_command(program: &str, path: &Path, target: PathRules) -> Command {
    let option = match target {
        PathRules::Posix => "-u",
        PathRules::Windows => "-w",
    };
    let mut command = Command::new(program);
    command.arg(option).arg(path);
    command
}

fn check_translation(status: ExitStatus, failure: &'static str) -> io::Result<()> {
    if !status.success() {
        return Err(io::Error::other(failure));
    }
    Ok(())
}

fn translated_name(text: &str) -> &str {
    text.strip_suffix('\n').unwrap_or(text)
}
