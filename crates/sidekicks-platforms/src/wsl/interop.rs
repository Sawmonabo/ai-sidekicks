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
                .map_err(|_| io::Error::other("the Windows CLI path is not text"))?;
            Ok(Some((self.folder_path.join(PROGRAM_FILE), program)))
        }
        #[cfg(not(windows))]
        Ok(None)
    }
}

/// Asks the host service to start this distribution's server. Fails outside WSL or if
/// interop is off, the Windows service is down or its CLI refuses the request.
pub fn start_terminal_bridge() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return start_in_distribution();
    #[cfg(not(target_os = "linux"))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this terminal is outside WSL",
    ))
}

#[cfg(target_os = "linux")]
fn start_in_distribution() -> io::Result<()> {
    use std::process::{Command, Stdio};

    let distribution = std::env::var("WSL_DISTRO_NAME")
        .map_err(|_| io::Error::other("this terminal is outside WSL"))?;
    let program = host_program()?;
    let status = Command::new(program)
        .args(["daemon", "bridge", "--distribution", &distribution])
        .stdin(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "the Windows CLI ended with {status}"
        )));
    }
    Ok(())
}

/// Replaces an installed guest CLI with the Windows CLI for daemon and hosted account commands.
/// Other commands continue here. Fails if the host cannot be reached or launched.
pub fn run_host_daemon_command(arguments: &[std::ffi::OsString]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if arguments.first().is_some_and(|arg| {
        arg == "daemon"
            || (arg == "account"
                && arguments.len() > 1
                && !arguments.iter().any(|arg| arg == "--help" || arg == "-h"))
    }) && !arguments.iter().any(|arg| {
        arg == crate::ISOLATED_HOME_OPTION
            || arg
                .to_string_lossy()
                .starts_with(&format!("{}=", crate::ISOLATED_HOME_OPTION))
    }) && std::env::var_os("WSL_DISTRO_NAME").is_some()
        && let Some(home) =
            super::guest::runtime_data(&std::env::current_exe()?).and_then(std::path::Path::parent)
    {
        use std::os::unix::process::CommandExt as _;

        if super::guest::is_isolated_home(home) {
            return Err(io::Error::other(
                "An isolated terminal cannot use the account's service.",
            ));
        }
        let mut command = std::process::Command::new(host_program()?);
        command.args(arguments);
        // Windows may have a desktop even when this terminal belongs to an SSH session.
        if matches!(arguments, [group, verb, ..] if group == "account" && verb == "login")
            && !arguments.iter().any(|arg| arg == "--no-browser")
            && !crate::can_open_browser_here()
        {
            command.arg("--no-browser");
        }
        // Keep the interop program's own terminal, signal handling and exit status.
        return Err(command.exec());
    }
    #[cfg(not(target_os = "linux"))]
    let _arguments = arguments;
    Ok(())
}

#[cfg(target_os = "linux")]
fn host_program() -> io::Result<std::path::PathBuf> {
    use crate::linux::address_opening::can_reach_display;
    use crate::run_folder::RUN_FOLDER_NAME;
    use std::process::Command;

    if !can_reach_display(&[]) {
        return Err(io::Error::other(
            "This terminal cannot start Windows programs, so sidekicks cannot do this from here. \
             Run it from a Windows terminal, or turn WSL interop back on.",
        ));
    }
    // /u preserves non-ASCII profile names. With /d no command processor AutoRun script runs.
    let output = Command::new("cmd.exe")
        .args(["/d", "/u", "/c", "set", "LOCALAPPDATA"])
        .output()?;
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
    let record = linux_path(folder)?
        .join(RUN_FOLDER_NAME)
        .join("run")
        .join(PROGRAM_FILE);
    linux_path(&std::fs::read_to_string(record)?)
}

#[cfg(target_os = "linux")]
fn linux_path(windows_path: &str) -> io::Result<std::path::PathBuf> {
    let output = std::process::Command::new("wslpath")
        .args(["-u", windows_path])
        .output()?;
    let text = std::str::from_utf8(&output.stdout).map_err(io::Error::other)?;
    let path = std::path::PathBuf::from(text.trim_end_matches(['\r', '\n']));
    if !output.status.success() || !path.is_absolute() {
        return Err(io::Error::other(
            "the Windows program folder could not be reached",
        ));
    }
    Ok(path)
}
