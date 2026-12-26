//! Bounded, noninteractive calls to the account's service and login managers.

use std::io;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::unistd::getuid;
use sidekicks_contracts::process_identity::ProcessIdentity;
use tokio::process::Command;
use tokio::runtime::Builder;
use tokio::time::timeout;
use zbus::proxy::CacheProperties;

use super::unit::{NAME, conflict};
use crate::linux::user_scope::{SYSTEMD_MANAGER_INTERFACE, SYSTEMD_OBJECT, SYSTEMD_SERVICE};
use crate::service::ScheduledProcess;
use crate::{
    EntryIdentity, check_private_run_folder, entry_identity, process_identity,
    session_runtime_folder, start_child_tree,
};

const RELOAD: &str = "The service registration changed. Run sidekicks daemon install again.";
const BAD_PROGRAM: &str = "The registered service program cannot run.";

const SYSTEMCTL: &str = "/usr/bin/systemctl";
const LOGINCTL: &str = "/usr/bin/loginctl";
const MANAGER_TIMEOUT: Duration = Duration::from_secs(10);

/// Only permanent enablement survives a reboot.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Enablement {
    Permanent,
    Runtime,
    Disabled,
}

/// Effective settings from one read of the user manager.
pub(super) struct State {
    pub(super) enablement: Enablement,
    pub(super) needs_reload: bool,
    pub(super) active: bool,
    process_id: u32,
    status: String,
}

impl State {
    /// Shares the launch checks between start, restart preflight and status.
    pub(super) fn readiness(&self, program: &Path) -> Result<(), &'static str> {
        if self.needs_reload {
            return Err(RELOAD);
        }
        if !super::can_run(program) {
            return Err(BAD_PROGRAM);
        }
        Ok(())
    }

    pub(super) fn process(&self, program: &Path) -> io::Result<ScheduledProcess> {
        if let Err(reason) = self.readiness(program) {
            return Ok(ScheduledProcess::Unavailable {
                reason,
                active: self.active,
            });
        }
        if !self.active {
            return Ok(ScheduledProcess::Inactive);
        }
        if self.process_id != 0
            && let Some(process) = process_identity(self.process_id)?
            && self.status == receipt(&process, entry_identity(program)?.identity)
        {
            return Ok(ScheduledProcess::Running(process));
        }
        Ok(ScheduledProcess::Unverified)
    }
}

// The daemon is deliberately not dumpable. Only it can inspect its mapped executable.
// Include the process generation so a restart cannot reuse the last process's status.
fn receipt(process: &ProcessIdentity, image: EntryIdentity) -> String {
    format!(
        "Running process {} since {} on boot {} with image {image}",
        process.process_id.get(),
        process.process_start_time.as_str(),
        process.boot_id.as_str()
    )
}

/// Reports the main process's image after it claims the data folder. The user manager accepts
/// notifications only from that process. Detached daemons and its descendants send nothing.
pub(crate) fn report_program() -> io::Result<()> {
    let pid = std::process::id();
    if std::env::var("SIDEKICKS_USER_SERVICE").as_deref() != Ok("1")
        || std::env::var("SYSTEMD_EXEC_PID")
            .ok()
            .and_then(|text| text.parse::<u32>().ok())
            != Some(pid)
    {
        return Ok(());
    }
    let socket = std::env::var_os("NOTIFY_SOCKET").ok_or_else(|| {
        io::Error::other("The user manager did not supply its notification socket.")
    })?;
    let address = match socket.as_bytes().split_first() {
        Some((b'@', name)) => SocketAddr::from_abstract_name(name)?,
        Some((b'/', _)) => SocketAddr::from_pathname(&socket)?,
        _ => return Err(io::Error::other("Invalid service notification socket.")),
    };
    let process = process_identity(pid)?.ok_or_else(|| io::Error::other("No service process."))?;
    let image = crate::posix::entry_identity::identity_of(&std::fs::metadata("/proc/self/exe")?);
    let message = format!("STATUS={}", receipt(&process, image));
    let sender = UnixDatagram::unbound()?;
    sender.set_write_timeout(Some(Duration::from_secs(1)))?;
    sender.send_to_addr(message.as_bytes(), &address)?;
    Ok(())
}

/// Reads this unit, distinguishing a missing unit from an override or a manager failure.
pub(super) fn inspect(path: &Path) -> io::Result<Option<State>> {
    let reply = systemctl(&[
        "show",
        "--all",
        "--property=LoadState,FragmentPath,DropInPaths,UnitFileState,NeedDaemonReload,MainPID,\
        StatusText,ActiveState,Job",
        NAME,
    ])?;
    let property = |key: &str| {
        reply
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once('=')?;
                (name == key).then_some(value)
            })
            .ok_or_else(|| io::Error::other(format!("systemd did not report {key} for {NAME}.")))
    };
    match property("LoadState")? {
        "not-found" => return Ok(None),
        "loaded" => {}
        "masked" => return Err(io::Error::other(format!("{NAME} is masked in systemd."))),
        state => {
            return Err(io::Error::other(format!(
                "systemd reports {NAME} as {state}."
            )));
        }
    }
    // A higher-priority unit, alias or unit-specific override could run a different command.
    if Path::new(property("FragmentPath")?) != path.join(NAME)
        || property("DropInPaths")?.contains(".service.d/")
    {
        return Err(conflict());
    }
    let enablement = match property("UnitFileState")? {
        "enabled" => Enablement::Permanent,
        "disabled" => Enablement::Disabled,
        "enabled-runtime" => Enablement::Runtime,
        _ => return Err(conflict()),
    };
    let process_id = property("MainPID")?.parse().map_err(io::Error::other)?;
    Ok(Some(State {
        enablement,
        needs_reload: property("NeedDaemonReload")? != "no",
        active: process_id != 0
            || !matches!(property("ActiveState")?, "inactive" | "failed")
            || !property("Job")?.is_empty(),
        process_id,
        status: property("StatusText")?.to_owned(),
    }))
}

/// Reads the calling account's actual linger setting. Fails if logind cannot report it.
pub(super) fn lingers() -> io::Result<bool> {
    let uid = getuid().to_string();
    let reply = run(
        command(LOGINCTL),
        &["show-user", &uid, "--property=Linger", "--value"],
    )?;
    match reply.trim() {
        "yes" => Ok(true),
        "no" => Ok(false),
        _ => Err(io::Error::other(
            "loginctl did not report whether lingering is on.",
        )),
    }
}

/// Enables and verifies lingering without asking for credentials. Surfaces policy refusals.
pub(super) fn enable_linger() -> io::Result<()> {
    if lingers()? {
        return Ok(());
    }
    run(command(LOGINCTL), &["enable-linger", &getuid().to_string()]).map_err(|error| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Could not enable lingering. Check that polkit is running and allows this account \
                 to enable lingering. {error}"
            ),
        )
    })?;
    if !lingers()? {
        return Err(io::Error::other("Lingering is still off for this account."));
    }
    Ok(())
}

fn runtime_folder() -> io::Result<PathBuf> {
    let runtime = session_runtime_folder().ok_or_else(|| {
        io::Error::other("The systemd user manager needs XDG_RUNTIME_DIR for this account.")
    })?;
    check_private_run_folder(&runtime).map_err(io::Error::other)?;
    Ok(runtime)
}

/// Checks where the manager actually searches before touching a unit or enabling lingering.
/// A shell can set a different XDG_CONFIG_HOME. Read just UnitPath as a list, preserving spaces.
pub(super) fn require_search_path(path: &Path) -> io::Result<()> {
    let bus = runtime_folder()?.join("bus");
    let paths = Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async { timeout(MANAGER_TIMEOUT, unit_paths(&bus)).await })
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?
        .map_err(|error| {
            io::Error::other(format!(
                "Could not read the user manager's unit paths. {error}"
            ))
        })?;
    if !paths.iter().any(|folder| Path::new(folder) == path) {
        return Err(io::Error::other(
            "The systemd user manager does not search this configuration folder. \
             Check XDG_CONFIG_HOME before installing the background service.",
        ));
    }
    Ok(())
}

async fn unit_paths(bus: &Path) -> zbus::Result<Vec<String>> {
    let stream = tokio::net::UnixStream::connect(bus).await?;
    let connection = zbus::connection::Builder::unix_stream(stream)
        .build()
        .await?;
    let manager: zbus::Proxy<'_> = zbus::proxy::Builder::new(&connection)
        .destination(SYSTEMD_SERVICE)?
        .path(SYSTEMD_OBJECT)?
        .interface(SYSTEMD_MANAGER_INTERFACE)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    manager.get_property("UnitPath").await
}

/// Addresses only this account's manager, without inherited bus or unit-path overrides.
/// Fails on an unsafe runtime directory or a failed command.
pub(super) fn systemctl(arguments: &[&str]) -> io::Result<String> {
    let runtime = runtime_folder()?;
    let mut command = command(SYSTEMCTL);
    command.arg("--user").env("XDG_RUNTIME_DIR", runtime);
    for name in ["HOME", "XDG_CONFIG_HOME"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    run(command, arguments)
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(["--no-ask-password", "--no-pager"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run(mut command: Command, arguments: &[&str]) -> io::Result<String> {
    let operation = format!(
        "{} {}",
        command.as_std().get_program().to_string_lossy(),
        arguments[0]
    );
    command.args(arguments);
    let output = Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut child = start_child_tree(command, std::process::id()).map_err(|error| {
                io::Error::new(error.kind(), format!("Could not run {operation}. {error}"))
            })?;
            let failure =
                match timeout(MANAGER_TIMEOUT, child.wait_with_output(None, 64 * 1024)).await {
                    Ok(Ok(output)) => return Ok(output),
                    Ok(Err(error)) => io::Error::other(error),
                    Err(error) => {
                        io::Error::new(io::ErrorKind::TimedOut, format!("{operation}: {error}"))
                    }
                };
            child.end_tree().await.map_err(|error| {
                io::Error::other(format!("{failure}. Could not stop {operation}. {error}"))
            })?;
            Err(failure)
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "{operation} failed ({}). {}",
            output.status,
            detail.split_whitespace().collect::<Vec<_>>().join(" ")
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}
