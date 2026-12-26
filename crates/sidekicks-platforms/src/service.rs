//! Registration and startup on systems whose scheduler owns the service across login sessions.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;
use sidekicks_contracts::process_identity::ProcessIdentity;

use crate::{DaemonInstance, ServiceOwner};

/// The login task's mode when the account has a second, noninteractive service.
pub const BANNERS_MODE: &str = "banners";

/// The refusal for a disabled account service.
pub const SERVICE_DISABLED: &str = "The background service is installed but turned off.";

/// The responder or its current executable differs from the scheduled program.
pub const SERVICE_MISMATCH: &str = "The running background service does not match its \
    registration. Run sidekicks daemon install again.";

/// What the scheduler knows about the process, independently of the saved registration.
#[derive(Debug)]
pub enum ScheduledProcess {
    /// The login task uses an account hold instead of tracking an individual process.
    LoginTask,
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
    /// Fails unless the live responder is still the process observed by the manager.
    pub fn verify(&self, responder: &ProcessIdentity) -> io::Result<()> {
        if let Self::Running(identity) = self
            && identity == responder
            && crate::pin_identified_process(identity)?.is_some()
        {
            return Ok(());
        }
        Err(io::Error::other(SERVICE_MISMATCH))
    }

    /// Whether the scheduler has a process or pending restart to stop.
    pub const fn is_active(&self) -> bool {
        match self {
            Self::Running(_) | Self::Unverified => true,
            Self::Unavailable { active, .. } => *active,
            Self::Inactive | Self::LoginTask => false,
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
        if self.registration == ScheduledRegistration::UserService {
            if startup.owner == ServiceOwner::None {
                return Ok(None);
            }
            if !startup.is_login_enabled {
                return Err(io::Error::other(SERVICE_DISABLED));
            }
            if let ScheduledProcess::Unavailable { reason, .. } = startup.process {
                return Err(io::Error::other(reason));
            }
        }
        Ok(Some(startup))
    }
}

/// The account's service registration. All calls block on the local scheduler.
pub trait ScheduledService: std::fmt::Debug + Sync {
    /// Reads startup settings. Refuses an unrecognized registration.
    fn read(&self) -> io::Result<ScheduledStartup>;

    /// Registers the program, using the scheduler's own prompt for an optional signed-out task.
    /// Fails if the account or executable is wrong or the scheduler refuses the registration.
    fn install(&self, program: &Path, owner: ServiceOwner, signed_out: bool) -> io::Result<()>;

    /// Starts the registered service unless already running. Fails if it cannot run.
    /// A refreshed password supersedes the last result recorded by the scheduler.
    fn start(&self, password_refreshed: bool) -> io::Result<()>;

    /// Removes the account's registration after shutdown. Fails if removal cannot finish.
    fn uninstall(&self) -> io::Result<()>;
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

/// Reads the signed-out registration on systems offering it through a scheduler.
pub fn while_signed_out() -> io::Result<Option<WhileSignedOut>> {
    scheduled_service()
        .map(|schedule| {
            schedule
                .service
                .read()
                .map(|startup| match startup.process {
                    ScheduledProcess::Unavailable { .. } | ScheduledProcess::Unverified => {
                        WhileSignedOut::Off
                    }
                    ScheduledProcess::Running(_)
                    | ScheduledProcess::LoginTask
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
        let _instance = instance;
        Ok(Some(Self {
            #[cfg(windows)]
            _mutex: None,
        }))
    }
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
    let _instance = instance;
    Ok(())
}

/// Whether a failure creating the account's hold or opening its named pipe means the name
/// has been claimed by another program.
pub fn is_connection_name_taken(error: &io::Error) -> bool {
    cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied
}

/// Removes a banner by its stable moment id from notification history. Systems without this
/// history and service processes outside the person's login session leave it to the poster.
pub fn withdraw_banner(moment_id: &str) -> io::Result<()> {
    #[cfg(windows)]
    return crate::windows::windowless_app::withdraw_banner(moment_id);
    #[cfg(not(windows))]
    {
        let _moment_id = moment_id;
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
