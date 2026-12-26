//! The Windows program alongside the running daemon, used from a distribution whose server
//! has stopped, and for service commands through the installed guest CLI.

use std::io;

use crate::DaemonRunFolder;

#[cfg(any(windows, target_os = "linux"))]
const PROGRAM_FILE: &str = "bridge.program";

impl DaemonRunFolder {
    /// The private file and program path Windows publishes for in-distribution clients.
    pub fn bridge_program(&self) -> io::Result<Option<(std::path::PathBuf, String)>> {
        #[cfg(windows)]
        {
            let program =
                crate::real_path(&std::env::current_exe()?)?.with_file_name("sidekicks.exe");
            let program = program
                .into_os_string()
                .into_string()
                .map_err(|_path| io::Error::other("the Windows CLI path is not text"))?;
            Ok(Some((self.folder_path.join(PROGRAM_FILE), program)))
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
    pub async fn service_path(self, path: &std::path::Path) -> io::Result<std::path::PathBuf> {
        #[cfg(target_os = "linux")]
        {
            if path
                .to_str()
                .is_some_and(|name| crate::PathRules::Windows.names_complete_location(name))
            {
                return Ok(path.to_owned());
            }
            let path = path.to_owned();
            tokio::time::timeout(super::CALL_DEADLINE, async {
                let absolute =
                    tokio::task::spawn_blocking(move || std::path::absolute(path)).await??;
                translated_path(&absolute, crate::PathRules::Windows).await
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
            let output = tokio::process::Command::new(&host.0)
                .args(["daemon", "bridge"])
                .arg(format!("--distribution={distribution}"))
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output()
                .await?;
            Ok((host, output))
        })
        .await?
    }
}

/// The Windows program discovered for this guest invocation.
pub struct HostCli(std::path::PathBuf);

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
async fn host_program() -> io::Result<std::path::PathBuf> {
    use crate::linux::address_opening::can_reach_display;
    use crate::run_folder::RUN_FOLDER_NAME;
    use tokio::process::Command;

    if std::env::var_os("WSL_DISTRO_NAME").is_none()
        || !tokio::task::spawn_blocking(|| can_reach_display(&[])).await?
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
    let run = translated_path(folder.as_ref(), crate::PathRules::Posix)
        .await?
        .join(RUN_FOLDER_NAME)
        .join("run");
    let program = tokio::task::spawn_blocking(move || {
        match crate::open_regular_file(&run, PROGRAM_FILE.as_ref())? {
            crate::RegularFileOpen::Opened(file) => io::read_to_string(file),
            crate::RegularFileOpen::Gone => Err(io::ErrorKind::NotFound.into()),
            crate::RegularFileOpen::Link | crate::RegularFileOpen::SpecialFile => Err(
                io::Error::other("the Windows CLI record is not a regular file"),
            ),
        }
    })
    .await??;
    translated_path(program.as_ref(), crate::PathRules::Posix).await
}

#[cfg(target_os = "linux")]
async fn translated_path(
    path: &std::path::Path,
    target: crate::PathRules,
) -> io::Result<std::path::PathBuf> {
    let option = match target {
        crate::PathRules::Posix => "-u",
        crate::PathRules::Windows => "-w",
    };
    let output = tokio::process::Command::new("wslpath")
        .arg(option)
        .arg(path)
        .kill_on_drop(true)
        .output()
        .await?;
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let path = text.strip_suffix('\n').unwrap_or(text);
    if !output.status.success()
        || path.contains(['\r', '\n'])
        || !target.names_complete_location(path)
    {
        return Err(io::Error::other("WSL could not translate the path"));
    }
    Ok(path.into())
}
