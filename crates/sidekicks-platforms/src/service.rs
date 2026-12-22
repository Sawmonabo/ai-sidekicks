//! Registration and startup on systems whose scheduler owns the service across login sessions.

use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::{DaemonInstance, ServiceOwner};

/// The login task's mode when the account has a second, noninteractive service.
pub const BANNERS_MODE: &str = "banners";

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
    /// The registration that starts the daemon, if any.
    pub owner: ServiceOwner,
    /// Whether the scheduler will start this account's task at login.
    pub is_login_enabled: bool,
    /// The registered executable, including a login task that starts a banner helper.
    pub program: Option<PathBuf>,
    /// Whether a task can run when the person signs out.
    pub while_signed_out: WhileSignedOut,
}

/// The account's service tasks. All calls block on the local scheduler.
pub trait ScheduledService: std::fmt::Debug + Sync {
    /// Reads both registrations. A task belonging to another account or program is refused.
    fn read(&self) -> io::Result<ScheduledStartup>;

    /// Registers the program, asking through the scheduler's own prompt for a signed-out start.
    /// Fails if the account or executable is wrong or the scheduler refuses the registration.
    fn install(&self, program: &Path, owner: ServiceOwner, signed_out: bool) -> io::Result<()>;

    /// Runs this account's tasks unless the service is alive. Fails if no task can run.
    /// A refreshed password supersedes the last result recorded by the scheduler.
    fn start(&self, password_refreshed: bool) -> io::Result<()>;

    /// Removes both registrations and the stopped service's token and status files.
    /// Fails if the service is still running or a removal fails.
    fn uninstall(&self) -> io::Result<()>;
}

/// This system's service scheduler, absent where the service starts another way.
pub fn scheduled_service() -> Option<&'static dyn ScheduledService> {
    #[cfg(windows)]
    return Some(&crate::windows::service::Scheduler);
    #[cfg(not(windows))]
    None
}

/// Reads the signed-out registration on systems offering it through a scheduler.
pub fn while_signed_out() -> io::Result<Option<WhileSignedOut>> {
    scheduled_service()
        .map(|service| service.read().map(|startup| startup.while_signed_out))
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

/// Checks this account's start settings and wakes a signed-in banner listener if necessary.
/// Fails if the scheduler refuses the read or launch. Never touches isolated services.
pub fn service_started(instance: &DaemonInstance) -> io::Result<()> {
    #[cfg(windows)]
    if matches!(instance, DaemonInstance::Account) {
        return crate::windows::service::service_started();
    }
    #[cfg(not(windows))]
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
