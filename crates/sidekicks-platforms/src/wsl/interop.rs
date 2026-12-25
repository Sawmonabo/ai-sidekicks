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

#[cfg(target_os = "linux")]
fn host_options(arguments: &[std::ffi::OsString]) -> Option<&[std::ffi::OsString]> {
    // A file after -- may itself be named --help or --isolated-home.
    let options = arguments
        .split(|arg| arg == "--")
        .next()
        .unwrap_or_default();
    let forward = options.first().is_some_and(|arg| {
        arg == "daemon"
            || ((arg == "account"
                || arg == "data"
                || arg == "crash"
                || arg == "open"
                || arg == "workflow")
                && arguments.len() > 1
                && !options.iter().any(|arg| arg == "--help" || arg == "-h"))
    }) && !options.iter().any(|arg| {
        arg == crate::ISOLATED_HOME_OPTION
            || arg
                .to_string_lossy()
                .starts_with(&format!("{}=", crate::ISOLATED_HOME_OPTION))
    });
    forward.then_some(options)
}

// Interop leaves paths in guest spelling. Only commands with a positional
// file need translation. Their options are flags and take no values.
#[cfg(target_os = "linux")]
fn file_argument(arguments: &[std::ffi::OsString]) -> Option<usize> {
    let group = arguments.first()?;
    let mut after_separator = false;
    let mut positional = arguments
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, argument)| {
            if after_separator {
                return true;
            }
            after_separator = *argument == "--";
            !argument.as_encoded_bytes().starts_with(b"-")
        });
    let (_, verb) = positional.next()?;
    if group == "workflow" && verb == "export" {
        positional.next()?; // The definition id stays in its original spelling.
    } else if !(group == "workflow" && verb == "import"
        || group == "data" && (verb == "restore" || verb == "export"))
    {
        return None;
    }
    positional.next().map(|(index, _)| index)
}

/// Replaces an installed guest CLI with the Windows CLI for commands owned by the host.
/// Other commands continue here. Fails if the host cannot be reached or launched.
pub fn run_host_daemon_command(arguments: &[std::ffi::OsString]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(options) = host_options(arguments)
        && let Some(home) =
            super::guest::runtime_data(&std::env::current_exe()?).and_then(std::path::Path::parent)
    {
        use std::os::unix::process::CommandExt as _;

        if super::guest::is_isolated_home(home) {
            return Err(io::Error::other(
                "An isolated terminal cannot use the account's service.",
            ));
        }
        // A stripped login environment must never redirect a guest data command to Linux.
        let distribution = std::env::var_os("WSL_DISTRO_NAME")
            .ok_or_else(|| io::Error::other("this terminal is outside WSL"))?;
        let mut command = std::process::Command::new(host_program()?);
        if let Some(index) = file_argument(arguments) {
            let path = std::path::absolute(&arguments[index])?;
            command
                .args(&arguments[..index])
                .arg(translated_path(&path, crate::PathRules::Windows)?)
                .args(&arguments[index + 1..]);
        } else {
            command.args(options);
            if matches!(options, [group, verb] if group == "daemon" && verb == "bridge") {
                command.arg("--distribution").arg(distribution);
            }
            // Windows may have a desktop even when this terminal belongs to an SSH session.
            if matches!(options, [group, verb, ..] if group == "account" && verb == "login")
                && !options.iter().any(|arg| arg == "--no-browser")
                && !crate::can_open_browser_here()
            {
                command.arg("--no-browser");
            }
            command.args(&arguments[options.len()..]);
        }
        // Keep the interop program's own terminal, signal handling and exit status.
        return Err(command.exec());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = arguments;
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
    let record = translated_path(folder.as_ref(), crate::PathRules::Posix)?
        .join(RUN_FOLDER_NAME)
        .join("run")
        .join(PROGRAM_FILE);
    translated_path(
        std::fs::read_to_string(record)?.as_ref(),
        crate::PathRules::Posix,
    )
}

#[cfg(target_os = "linux")]
fn translated_path(
    path: &std::path::Path,
    target: crate::PathRules,
) -> io::Result<std::path::PathBuf> {
    let option = match target {
        crate::PathRules::Posix => "-u",
        crate::PathRules::Windows => "-w",
    };
    let output = std::process::Command::new("wslpath")
        .arg(option)
        .arg(path)
        .output()?;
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

#[cfg(all(test, target_os = "linux"))]
#[test]
fn a_backup_name_cannot_redirect_a_guest_restore_to_the_linux_service() {
    use std::ffi::OsString;

    for name in ["--help", "-h", "--isolated-home", "--isolated-home=folder"] {
        let restore = ["data", "restore", "--yes", "--", name].map(OsString::from);
        assert_eq!(host_options(&restore), Some(&restore[..3]));
        let options = ["data", "restore", name].map(OsString::from);
        assert!(host_options(&options).is_none());
    }
}
