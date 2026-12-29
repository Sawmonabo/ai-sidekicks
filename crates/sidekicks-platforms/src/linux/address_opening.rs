//! A terminal gives web addresses to the desktop opener or, inside WSL, the Windows browser.
//! An app link needs its scheme registered with the Linux desktop.

use std::io::{self, ErrorKind};
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use nix::unistd::{AccessFlags, access};
use sidekicks_contracts::web_address::WebAddress;

use crate::address_opening::no_handler_error;
use crate::linux::{KERNEL_RELEASE_PATH, is_wsl_kernel};
use crate::posix::executable_file::is_executable_file;
use crate::wait_for_exit;

/// The variables a graphical session names its display in.
pub(crate) const DISPLAY_VARIABLES: [&str; 3] = ["DISPLAY", "WAYLAND_DISPLAY", "MIR_SOCKET"];

/// The entry WSL registers to run Windows programs from a distribution; its first line says
/// whether that interop is on.
const WSL_INTEROP_ENTRY_PATH: &str = "/proc/sys/fs/binfmt_misc/WSLInterop";

/// Never resolve a host executable or DLL relative to the terminal's current folder.
const WINDOWS_SYSTEM_FOLDER: &str = "/mnt/c/Windows/System32";
const WINDOWS_URL_HANDLER: &str = "rundll32.exe";

/// Opens `address` in the registered application. Only a web address can cross into Windows.
/// Fails for a missing scheme, an absent registration or a launcher that cannot open the address.
pub fn open_address(address: &str) -> io::Result<()> {
    let (scheme, rest) = address.split_once(':').ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidInput, "the address to open has no scheme")
    })?;
    let is_web = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http");
    if is_web {
        // WSL flattens the arguments into a Windows command line. Refuse anything the URL
        // parser would repair or that could end the argument.
        if rest.starts_with("///")
            || address.contains(['"', '\\'])
            || address.chars().any(|c| c.is_whitespace() || c.is_control())
            || WebAddress::new(address).is_none_or(|web| web.as_str() != address)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid browser address",
            ));
        }
        // A failed spawn leaves the Linux handler available. Once started, never open twice.
        let system = Path::new(WINDOWS_SYSTEM_FOLDER);
        if let Some(socket) = windows_browser_socket()
            && let Ok(child) = Command::new(system.join(WINDOWS_URL_HANDLER))
                .current_dir(system)
                .env_clear()
                .env("WSL_INTEROP", socket)
                .args(["url.dll,FileProtocolHandler", address])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        {
            return wait_for_browser_launcher(child);
        }
    } else {
        check_handler(scheme)?;
    }
    // xdg-open may stay alive until the browser closes. Check only for prompt failures.
    match Command::new("xdg-open")
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(mut child) => {
            if is_web
                && wait_for_exit(child.id(), Some(Duration::from_secs(2)))?
                && !child.wait()?.success()
            {
                return Err(io::Error::other("the browser launcher failed"));
            }
            Ok(())
        }
        Err(error) if is_web && error.kind() == ErrorKind::NotFound => {
            let child = Command::new("/usr/bin/gio")
                .args(["open", address])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| tool_start_error("gio", &error))?;
            wait_for_browser_launcher(child)
        }
        Err(error) => Err(tool_start_error("xdg-open", &error)),
    }
}

// An unregistered app link has a distinct command-line error.
fn check_handler(scheme: &str) -> io::Result<()> {
    let handler_query = Command::new("xdg-mime")
        .args(["query", "default", &format!("x-scheme-handler/{scheme}")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| tool_start_error("xdg-mime", &error))?;
    if !handler_query.status.success() {
        return Err(io::Error::other(format!(
            "xdg-mime could not name the address's application ({})",
            handler_query.status
        )));
    }
    if handler_query.stdout.trim_ascii().is_empty() {
        return Err(no_handler_error());
    }
    Ok(())
}

// The launcher exits after dispatch. A timeout or an uncertain result must not start a second tab.
fn wait_for_browser_launcher(mut child: Child) -> io::Result<()> {
    let exited = wait_for_exit(child.id(), Some(Duration::from_secs(10)));
    if !matches!(exited, Ok(true)) {
        child.kill()?;
        child.wait()?;
        exited?;
        return Err(ErrorKind::TimedOut.into());
    }
    if !child.wait()?.success() {
        return Err(io::Error::other("the browser launcher failed"));
    }
    Ok(())
}

// The terminal's own socket can be absent in a service or a restricted distribution.
fn windows_browser_socket() -> Option<PathBuf> {
    let socket = PathBuf::from(std::env::var_os("WSL_INTEROP")?);
    (socket.is_absolute()
        && windows_interop_enabled()
        && socket.metadata().ok()?.file_type().is_socket()
        && access(socket.as_path(), AccessFlags::W_OK).is_ok()
        && is_executable_file(&Path::new(WINDOWS_SYSTEM_FOLDER).join(WINDOWS_URL_HANDLER)))
    .then_some(socket)
}

/// Whether this terminal has a graphical Linux session or can launch a Windows browser.
pub(crate) fn can_reach_display(environment: &[(String, String)]) -> bool {
    environment.iter().any(|(_, value)| !value.is_empty()) || windows_browser_socket().is_some()
}

/// WSL's kernel can start Windows programs. An unreadable entry cannot confirm interop.
pub(crate) fn windows_interop_enabled() -> bool {
    std::fs::read(KERNEL_RELEASE_PATH).is_ok_and(|release| is_wsl_kernel(&release))
        && std::fs::read(WSL_INTEROP_ENTRY_PATH).is_ok_and(|entry| {
            entry.split(|byte| *byte == b'\n').next() == Some(b"enabled".as_slice())
        })
}

// A tool that cannot start, kept apart from `NotFound` so a missing `xdg-utils` never reads as an
// address no application claims.
fn tool_start_error(tool: &str, error: &io::Error) -> io::Error {
    io::Error::other(format!("{tool} could not start: {error}"))
}
