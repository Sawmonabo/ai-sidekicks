//! Registration and startup on systems whose scheduler owns the service across login sessions.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sidekicks_contracts::process_identity::ProcessIdentity;

use crate::{DaemonInstance, EntryIdentity, PinnedProcess, ServiceOwner};

/// The login task's mode when the account has a second, noninteractive service.
pub const BANNERS_MODE: &str = "banners";

/// The refusal for a disabled account service.
pub const SERVICE_DISABLED: &str = "The background service is installed but turned off.";

/// The responder or its current executable differs from the scheduled program.
pub const SERVICE_MISMATCH: &str = "The running background service does not match its \
    registration. Run sidekicks daemon install again.";

/// The registration changed between selection and a guarded operation.
pub(crate) const REGISTRATION_CHANGED: &str =
    "The background service registration changed. Try again.";

/// Who updates an installed desktop and its bundled background service together.
#[derive(Clone, Copy, Debug)]
pub enum PackagedUpdate {
    /// The app checks whether this installation supports its built-in updater.
    Desktop,
    /// The distribution updates the package through this command.
    PackageManager(&'static str),
    /// An installer owns this package but has no known update command.
    Installer,
}

impl fmt::Display for PackagedUpdate {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Desktop => {
                output.write_str("Update the app and its background service in Settings › General.")
            }
            Self::PackageManager(command) => write!(output, "Update with {command}"),
            Self::Installer => output.write_str("Update AI Sidekicks through its installer."),
        }
    }
}

/// What the scheduler knows about the process, independently of the saved registration.
#[derive(Debug)]
pub enum ScheduledProcess {
    /// The active account task and the executable it was registered to run.
    LoginTask {
        /// The registered file's identity.
        image: crate::EntryIdentity,
        /// Whether the login task took over the service in banners mode.
        banners: bool,
    },
    /// No process or pending restart.
    Inactive,
    /// A launch or restart is pending, or its program differs from the registration.
    Unverified,
    /// The manager's main process published the registered executable's identity.
    Running(ProcessIdentity),
    /// The saved registration cannot start its program.
    Unavailable {
        /// Why the registration needs repair.
        reason: &'static str,
        /// Whether a stop still needs to cancel an active or pending service.
        active: bool,
    },
}

impl ScheduledProcess {
    /// Fails unless the live responder matches the manager's process or active task action.
    pub fn verify(&self, responder: &ProcessIdentity) -> io::Result<()> {
        if let Self::Running(identity) = self
            && identity == responder
            && crate::pin_identified_process(identity)?.is_some()
        {
            return Ok(());
        }
        if let Self::LoginTask { image, banners } = self
            && let Some(process) = crate::pin_identified_process(responder)?
            && let Some((_, _, [first, None])) =
                crate::read_verified_helper_arguments(&process, std::slice::from_ref(image))?
            && first.as_deref() == banners.then_some(BANNERS_MODE)
        {
            return Ok(());
        }
        Err(io::Error::other(SERVICE_MISMATCH))
    }

    /// Whether the scheduler has a process or pending restart to stop.
    pub const fn is_active(&self) -> bool {
        match self {
            Self::Running(_) | Self::LoginTask { .. } | Self::Unverified => true,
            Self::Unavailable { active, .. } => *active,
            Self::Inactive => false,
        }
    }
}

/// How the background service runs while the person is signed out.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WhileSignedOut {
    /// Installed and enabled.
    On,
    /// Only the login session can run the service.
    Off,
    /// The scheduler could not sign in using its stored password.
    PasswordOutOfDate,
    /// The service runs but cannot reach the person's distributions without a login session.
    WslSessionsWait,
}

/// What the scheduler has registered for this account.
#[derive(Debug)]
pub struct ScheduledStartup {
    /// The scheduler's current process, separate from its next start.
    pub process: ScheduledProcess,
    /// The registration that starts the daemon, if any.
    pub owner: ServiceOwner,
    /// Whether the scheduler will start this account's task at login.
    pub is_login_enabled: bool,
    /// The registered executable, including a login task that starts a banner helper.
    pub program: Option<PathBuf>,
    /// Whether a task can run when the person signs out.
    pub while_signed_out: WhileSignedOut,
}

/// The owner and program selected before a cold start. Recheck them under the scheduler's
/// launch guard and again against the registration that answers the handshake.
#[derive(Clone, Debug)]
pub struct SelectedService {
    /// The expected registration owner when the scheduler rechecks the selection.
    pub(crate) owner: ServiceOwner,
    program: PathBuf,
    requested: Option<PathBuf>,
}

impl SelectedService {
    /// Selects the actual file to register. Fails if its path cannot be resolved.
    pub fn for_install(owner: ServiceOwner, program: &Path) -> io::Result<Self> {
        let resolved = crate::real_path(program)?;
        Ok(Self {
            owner,
            requested: (program != resolved).then(|| program.to_owned()),
            program: resolved,
        })
    }

    /// Returns the canonical selection. Refuses a redirected argument or registered path.
    pub fn checked_program(&self) -> io::Result<&Path> {
        if let Some(path) = &self.requested
            && crate::real_path(path)? != self.program
        {
            return Err(io::Error::other(REGISTRATION_CHANGED));
        }
        if crate::real_path(&self.program)? != self.program {
            return Err(io::Error::other(REGISTRATION_CHANGED));
        }
        Ok(&self.program)
    }

    /// Refuses a removed, replaced or disabled registration.
    pub fn check(&self, startup: &ScheduledStartup) -> io::Result<()> {
        self.check_program(startup.owner, startup.program.as_deref())?;
        startup.require_startable()
    }

    /// Refuses an absent program or a different owner or path before scheduler dispatch.
    pub(crate) fn check_program(
        &self,
        owner: ServiceOwner,
        program: Option<&Path>,
    ) -> io::Result<()> {
        if owner != self.owner || program != Some(self.checked_program()?) {
            return Err(io::Error::other(REGISTRATION_CHANGED));
        }
        Ok(())
    }
}

impl ScheduledStartup {
    /// Fails if neither task can serve the account, or the registration needs repair.
    pub fn require_startable(&self) -> io::Result<()> {
        if self.owner != ServiceOwner::None
            && !self.is_login_enabled
            && !matches!(
                self.while_signed_out,
                WhileSignedOut::On | WhileSignedOut::WslSessionsWait
            )
        {
            return Err(io::Error::other(SERVICE_DISABLED));
        }
        if let ScheduledProcess::Unavailable { reason, .. } = self.process {
            return Err(io::Error::other(reason));
        }
        Ok(())
    }
}

/// The session uses a different home from the one the service manager would serve.
#[derive(Debug, thiserror::Error)]
#[error("HOME does not name this account's home folder")]
pub struct ServiceHomeMismatch;

/// How the scheduler registers this account's service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduledRegistration {
    /// Start creates the login task. A separate signed-out task is optional.
    LoginTasks,
    /// Only an explicit install registers the service, including operation after logout.
    UserService,
}

/// The scheduler and the registration it supports.
#[derive(Clone, Copy, Debug)]
pub struct ServiceSchedule {
    /// The operations on the account's registration.
    pub service: &'static dyn ScheduledService,
    /// Whether the registration is explicit or created at first start.
    pub registration: ScheduledRegistration,
    /// Cancels automatic restarts after a requested stop where the scheduler can queue one.
    pub cancel_restart: Option<fn() -> io::Result<()>>,
}

impl ServiceSchedule {
    /// Reads the registration to start, returning none for an unregistered detached launch.
    /// Fails if the scheduler cannot read the registration or the person disabled the service.
    pub fn read_for_start(self) -> io::Result<Option<ScheduledStartup>> {
        let startup = self.service.read()?;
        if self.detached(&startup) {
            return Ok(None);
        }
        startup.require_startable()?;
        Ok(Some(startup))
    }

    /// Records the selection in `pending` before installation or launch, leaving it empty
    /// for a detached start. Refuses a changed selection, a disabled or conflicting
    /// registration or a scheduler failure, which may follow a partial start.
    pub fn start(
        self,
        startup: &ScheduledStartup,
        owner: ServiceOwner,
        program: &Path,
        pending: &mut Option<SelectedService>,
    ) -> io::Result<()> {
        if self.detached(startup) {
            if pending.is_some() {
                return Err(io::Error::other(REGISTRATION_CHANGED));
            }
            return Ok(());
        }
        let installing = startup.owner == ServiceOwner::None
            || (owner == ServiceOwner::App && startup.owner == owner && startup.is_login_enabled);
        let selected = if installing {
            SelectedService::for_install(owner, program)?
        } else {
            startup.require_startable()?;
            SelectedService {
                owner: startup.owner,
                program: startup.program.clone().ok_or(io::ErrorKind::NotFound)?,
                requested: None,
            }
        };
        let needs_install = installing && startup.program.as_ref() != Some(&selected.program);
        if needs_install && startup.while_signed_out != WhileSignedOut::Off {
            return Err(io::Error::other(
                "The signed-out task uses a different program. Reinstall the service.",
            ));
        }
        if let Some(previous) = pending {
            previous.check_program(selected.owner, Some(&selected.program))?;
        }
        // A task can run even if registering or starting its companion then fails.
        let selected = pending.get_or_insert(selected);
        if needs_install {
            self.service.install(selected, false)?;
        }
        self.service.start(selected, false)
    }

    fn detached(self, startup: &ScheduledStartup) -> bool {
        self.registration == ScheduledRegistration::UserService
            && startup.owner == ServiceOwner::None
    }
}

/// The account's service registration. All calls block on the local scheduler.
pub trait ScheduledService: std::fmt::Debug + Sync {
    /// Reads startup settings. Refuses an unrecognized registration.
    fn read(&self) -> io::Result<ScheduledStartup>;

    /// Registers the program, using the scheduler's own prompt for an optional signed-out task.
    /// Fails if the account or executable is wrong or the scheduler refuses the registration.
    fn install(&self, selected: &SelectedService, signed_out: bool) -> io::Result<()>;

    /// Starts the registered service unless already running. Fails if it cannot run.
    /// A refreshed password supersedes the last result recorded by the scheduler.
    fn start(&self, selected: &SelectedService, password_refreshed: bool) -> io::Result<()>;

    /// Removes the account's registration after shutdown. Fails if removal cannot finish.
    fn uninstall(&self) -> io::Result<()>;
}

/// The app whose installation contains this program, if any. The two packaged
/// launchers share the desktop's resource layout.
pub(crate) fn desktop_installation(program: &Path) -> Option<&Path> {
    #[cfg(target_os = "macos")]
    let suffix = "Contents/Resources/service/bin";
    #[cfg(not(target_os = "macos"))]
    let suffix = "resources/service/bin";
    program
        .parent()
        .filter(|bin| bin.ends_with(suffix))?
        .ancestors()
        .nth(Path::new(suffix).components().count())
}

/// The update owner for a packaged service, or none for a standalone release.
/// Fail if the selected package marker cannot be read.
pub fn packaged_service_update(program: &Path) -> io::Result<Option<PackagedUpdate>> {
    let installation = desktop_installation(program);
    #[cfg(target_os = "linux")]
    return installation
        .map(crate::linux::service::package_update)
        .transpose();
    #[cfg(not(target_os = "linux"))]
    Ok(installation.map(|_| PackagedUpdate::Desktop))
}

/// This system's service scheduler, absent where the service starts another way.
pub fn scheduled_service() -> Option<ServiceSchedule> {
    #[cfg(windows)]
    return Some(ServiceSchedule {
        service: &crate::windows::service::Scheduler,
        registration: ScheduledRegistration::LoginTasks,
        cancel_restart: None,
    });
    #[cfg(target_os = "linux")]
    return Some(ServiceSchedule {
        service: &crate::linux::service::UserService,
        registration: ScheduledRegistration::UserService,
        cancel_restart: Some(crate::linux::service::stop),
    });
    #[cfg(not(any(windows, target_os = "linux")))]
    None
}

/// Read the desktop's signed-out setting. Linux lingering belongs to the CLI registration.
/// Fail if the scheduler refuses the read.
pub fn while_signed_out() -> io::Result<Option<WhileSignedOut>> {
    scheduled_service()
        .filter(|schedule| schedule.registration == ScheduledRegistration::LoginTasks)
        .map(|schedule| {
            schedule
                .service
                .read()
                .map(|startup| match startup.process {
                    ScheduledProcess::Unavailable { .. } | ScheduledProcess::Unverified => {
                        WhileSignedOut::Off
                    }
                    ScheduledProcess::Running(_)
                    | ScheduledProcess::LoginTask { .. }
                    | ScheduledProcess::Inactive => startup.while_signed_out,
                })
        })
        .transpose()
}

/// The local hold that prevents another login session from starting a second account daemon.
#[must_use]
pub struct ServiceHold {
    #[cfg(windows)]
    _mutex: Option<std::os::windows::io::OwnedHandle>,
}

impl ServiceHold {
    /// Takes the hold until drop, returning none when another start has it. An isolated instance
    /// uses its private data folder lock alone and never claims the account's name.
    pub fn take(instance: &DaemonInstance) -> io::Result<Option<Self>> {
        #[cfg(windows)]
        if matches!(instance, DaemonInstance::Account) {
            return crate::windows::service::take_mutex().map(|hold| {
                hold.map(|mutex| Self {
                    _mutex: Some(mutex),
                })
            });
        }
        #[cfg(not(windows))]
        let _ = instance;
        Ok(Some(Self {
            #[cfg(windows)]
            _mutex: None,
        }))
    }
}

/// The mapped image to report where containment prevents another process from reading it.
/// Fails if the executable cannot be identified.
pub fn service_image() -> io::Result<Option<EntryIdentity>> {
    #[cfg(target_os = "linux")]
    return crate::linux::running_program::mapped_image().map(Some);
    #[cfg(not(target_os = "linux"))]
    Ok(None)
}

/// Require both pins to name the same live service running the selected file. Linux
/// reports its own mapped image on the pinned link. Other systems inspect the process.
pub fn verify_service_program(
    peer: &PinnedProcess,
    process: &PinnedProcess,
    expected: EntryIdentity,
    reported: Option<&str>,
) -> io::Result<()> {
    let mismatch = || io::Error::other(SERVICE_MISMATCH);
    let selected = process.record()?.ok_or_else(mismatch)?;
    let answering = peer.record()?.ok_or_else(mismatch)?;
    if !selected.same_process(&answering) {
        return Err(mismatch());
    }
    #[cfg(target_os = "linux")]
    let matches = reported == Some(expected.to_string().as_str())
        && !peer.wait_for_exit(std::time::Duration::ZERO)?;
    #[cfg(not(target_os = "linux"))]
    let matches = {
        let _ = reported;
        crate::read_verified_helper_arguments(process, &[expected])?.is_some()
    };
    if !matches {
        return Err(mismatch());
    }
    Ok(())
}

/// Reports the started program or wakes a signed-in banner listener if necessary.
/// Fails if the scheduler refuses the read or launch. Never touches isolated services.
pub fn service_started(instance: &DaemonInstance) -> io::Result<()> {
    #[cfg(windows)]
    if matches!(instance, DaemonInstance::Account) {
        return crate::windows::service::service_started();
    }
    #[cfg(target_os = "linux")]
    if matches!(instance, DaemonInstance::Account) {
        return crate::linux::service::manager::report_program();
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = instance;
    Ok(())
}

/// Whether this login helper should take over from the signed-out task. Fails if the
/// registration cannot be read or this process no longer matches its enabled login action.
pub fn needs_login_service() -> io::Result<bool> {
    #[cfg(windows)]
    return crate::windows::service::needs_login_service();
    #[cfg(not(windows))]
    Err(io::Error::new(io::ErrorKind::Unsupported, "no login task"))
}

/// Whether a failure creating the account's hold or opening its named pipe means the name
/// has been claimed by another program.
pub fn is_connection_name_taken(error: &io::Error) -> bool {
    cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied
}

/// Removes a banner by its posted id and group from notification history. Systems without this
/// history and service processes outside the person's login session leave it to the poster.
pub fn withdraw_banner(moment_id: &str, group_id: &str) -> io::Result<()> {
    #[cfg(windows)]
    return crate::windows::windowless_app::withdraw_banner(moment_id, group_id);
    #[cfg(not(windows))]
    {
        let _ = (moment_id, group_id);
        Ok(())
    }
}

/// Stable ids of the app's banners still present in this session's notification history.
/// Empty where the account's history is unavailable outside a login session.
pub fn posted_banners() -> io::Result<std::collections::HashSet<String>> {
    #[cfg(windows)]
    return crate::windows::windowless_app::posted_banners();
    #[cfg(not(windows))]
    Ok(std::collections::HashSet::new())
}
