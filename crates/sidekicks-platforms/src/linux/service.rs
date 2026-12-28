//! One explicitly installed systemd user service. On an unregistered account an ordinary start
//! does not require systemd, logind, or a session bus.

use std::fs;
use std::io;
use std::path::Path;

use crate::linux::service::manager::{Enablement, inspect, systemctl};
use crate::linux::service::unit::{Directory, NAME, Unit, conflict, unit_contents};
use crate::posix::executable_file::is_executable_file;
use crate::service::{
    PackagedUpdate, SERVICE_DISABLED, ScheduledProcess, ScheduledService, ScheduledStartup,
    SelectedService, WhileSignedOut,
};
use crate::{ServiceOwner, real_path};

pub(crate) mod manager;
mod unit;

/// The service runs as the calling account, even when lingering starts it before login.
#[derive(Debug)]
pub(crate) struct UserService;

/// Read only the installed resources' marker. Reject unsafe, unreadable or oversized entries.
pub(crate) fn package_update(root: &Path) -> io::Result<PackagedUpdate> {
    use std::io::Read as _;

    let resources = root.join("resources");
    let folder = crate::HeldFolder::open_stored(root, &resources)?;
    let Some((file, _)) = folder.open_regular_file(&resources, Path::new("package-type"))? else {
        return Ok(PackagedUpdate::Desktop);
    };
    let mut kind = String::new();
    file.take(65).read_to_string(&mut kind)?;
    if kind.len() > 64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(match kind.trim() {
        "deb" => PackagedUpdate::PackageManager("sudo apt update && sudo apt upgrade"),
        "rpm" => PackagedUpdate::PackageManager("sudo dnf upgrade"),
        "AppImage" => PackagedUpdate::Desktop,
        _ => PackagedUpdate::Installer,
    })
}

/// Holds the registered file and directory through a read or stop. A session without a
/// user manager can still run an unregistered daemon.
fn registration() -> io::Result<Option<(Directory, Unit)>> {
    let path = Directory::location()?;
    match fs::symlink_metadata(path.join(NAME)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // An invocation without the manager's XDG_CONFIG_HOME can miss a disabled
            // registration. Do not launch beside it. A session without a user manager
            // still starts an unregistered daemon without requiring systemd.
            if let Some(runtime) = crate::session_runtime_folder()
                && runtime.join("systemd/private").try_exists()?
                && inspect(&path)?.is_some()
            {
                return Err(conflict());
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
        Ok(_) => {}
    }
    let directory = Directory::open(path, false)?;
    let unit = directory.read()?.ok_or_else(conflict)?;
    Ok(Some((directory, unit)))
}

impl ScheduledService for UserService {
    fn read(&self) -> io::Result<ScheduledStartup> {
        let Some((directory, unit)) = registration()? else {
            return Ok(ScheduledStartup {
                process: ScheduledProcess::Inactive,
                owner: ServiceOwner::None,
                is_login_enabled: false,
                program: None,
                while_signed_out: WhileSignedOut::Off,
            });
        };
        // A command interrupted after writing the unit can leave it unloaded. Keep it
        // registered so only a fresh install can finish enabling it.
        let (enabled, process) = match inspect(&directory.path)? {
            Some(state) => (
                state.enablement == Enablement::Permanent,
                state.process(&unit.program)?,
            ),
            None => (false, ScheduledProcess::Inactive),
        };
        Ok(ScheduledStartup {
            process,
            owner: ServiceOwner::CommandLine,
            is_login_enabled: enabled,
            program: Some(unit.program),
            while_signed_out: if enabled && manager::lingers()? {
                WhileSignedOut::On
            } else {
                WhileSignedOut::Off
            },
        })
    }

    fn install(&self, selected: &SelectedService, signed_out: bool) -> io::Result<()> {
        if selected.owner != ServiceOwner::CommandLine || signed_out {
            return Err(io::Error::other(
                "Use sidekicks daemon install to register the user service.",
            ));
        }
        let program = selected.checked_program()?;
        if !can_run(program) {
            return Err(io::Error::other("The service needs a local executable."));
        }
        let contents = unit_contents(program)?;
        let path = Directory::location()?;
        manager::require_search_path(&path)?;
        let directory = Directory::open(path, true)?;
        let existing = inspect(&directory.path)?;
        let previous = directory.read()?;
        if previous.is_none() && existing.is_some() {
            return Err(conflict());
        }
        // Leave the registration and any running daemon alone on a policy refusal.
        selected.checked_program()?;
        manager::enable_linger()?;
        let changed = previous.as_ref().is_none_or(|unit| unit.program != program);
        if changed {
            selected.checked_program()?;
            directory.write(previous.as_ref(), &contents)?;
        }
        let state = match existing {
            Some(state) if !changed && !state.needs_reload => state,
            _ => {
                systemctl(&["daemon-reload"])?;
                inspect(&directory.path)?.ok_or_else(conflict)?
            }
        };
        let installed = if state.enablement == Enablement::Permanent {
            state
        } else {
            systemctl(&["enable", NAME])?;
            inspect(&directory.path)?.ok_or_else(conflict)?
        };
        if installed.enablement != Enablement::Permanent {
            return Err(io::Error::other(
                "systemd did not enable the background service.",
            ));
        }
        installed.readiness(program).map_err(io::Error::other)
    }

    fn start(&self, selected: &SelectedService, _password_refreshed: bool) -> io::Result<()> {
        let directory = Directory::open(Directory::location()?, false)?;
        let unit = directory.read()?.ok_or_else(conflict)?;
        selected.check_program(ServiceOwner::CommandLine, Some(&unit.program))?;
        let state = inspect(&directory.path)?.ok_or_else(conflict)?;
        if state.enablement != Enablement::Permanent {
            return Err(io::Error::other(SERVICE_DISABLED));
        }
        state.readiness(&unit.program).map_err(io::Error::other)?;
        systemctl(&["start", NAME])?;
        // Type=exec may return before the program claims its data folder. The client
        // verifies the manager's process and image once the daemon answers the handshake.
        Ok(())
    }

    fn uninstall(&self) -> io::Result<()> {
        let directory = Directory::open(Directory::location()?, false)?;
        let unit = directory.read()?.ok_or_else(conflict)?;
        if inspect(&directory.path)?.is_none() {
            systemctl(&["daemon-reload"])?;
            inspect(&directory.path)?.ok_or_else(conflict)?;
        }
        // The client drained the service. Cancel any pending automatic restart before removal.
        // Lingering belongs to the account and can support other services too.
        stop_unit(&directory.path)?;
        systemctl(&["disable", NAME])?;
        let mut state = inspect(&directory.path)?.ok_or_else(conflict)?;
        if state.enablement == Enablement::Runtime {
            systemctl(&["disable", "--runtime", NAME])?;
            state = inspect(&directory.path)?.ok_or_else(conflict)?;
        }
        if state.enablement != Enablement::Disabled || state.active {
            return Err(io::Error::other("The service is still enabled or running."));
        }
        directory.remove(&unit)?;
        systemctl(&["daemon-reload"])?;
        Ok(())
    }
}

fn can_run(program: &Path) -> bool {
    is_executable_file(program)
        && real_path(program).is_ok_and(|path| path == program)
        && crate::wsl::runtime_data(program).is_none()
}

/// Cancels a pending restart even if the service has not yet bound a socket.
pub(crate) fn stop() -> io::Result<()> {
    if let Some((directory, _unit)) = registration()?
        && inspect(&directory.path)?.is_some_and(|state| state.active)
    {
        stop_unit(&directory.path)?;
    }
    Ok(())
}

fn stop_unit(path: &Path) -> io::Result<()> {
    systemctl(&["stop", NAME])?;
    if inspect(path)?.ok_or_else(conflict)?.active {
        return Err(io::Error::other("The background service is still running."));
    }
    Ok(())
}
