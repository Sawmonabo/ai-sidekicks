//! The service's registration to start at login, as the daemon commands use it: who owns it, its
//! install and its removal, behind one trait so a test can answer for the system's service
//! manager; a registration failure turned into the run's failure; this program run again as the
//! account from a run with root's rights; and the line `daemon status` prints for it, this
//! account's system service that runs while the person is logged out read before the login agent.

use std::error::Error;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context as _;
use sidekicks_platforms::service::{
    SERVICE_DISABLED, ScheduledRegistration, ScheduledStartup, ServiceHomeMismatch, ServiceSchedule,
};
use sidekicks_platforms::{
    LoginAgentSelection, ServiceInstall, ServiceOwner, ServiceRegistration,
    ServiceRegistrationError, SystemServiceOwner, wait_through_ctrl_c,
};

use crate::daemon_program::this_program;
use crate::exit_codes::{CommandFailure, ExitCode};

/// The line for a login agent the person turned off in Login Items, which `daemon status` prints
/// and a start fails with.
pub(crate) const TURNED_OFF_IN_LOGIN_ITEMS: &str = "The background service is installed but turned \
     off in System Settings › General › Login Items & Extensions.";

/// How a step run as root failed, as the person is told it.
pub(crate) enum RootStepFailure {
    /// The person canceled the administrator password prompt.
    Canceled,
    /// The step ran and failed, or its program could not run: macOS's own message, or what could
    /// not be started.
    NotDone {
        /// The message, in macOS's words where it gave one.
        message: String,
    },
    /// A failure before the step ran, such as the account's read.
    Other(ServiceRegistrationError),
}

/// Whether the service starts at login, as `daemon status` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoginStart {
    /// No registration starts it.
    NotInstalled,
    /// The account registration is installed but disabled in the scheduler.
    Disabled(ScheduledRegistration),
    /// The command line's own login agent, which the person turned off in Login Items.
    TurnedOff,
    /// The command line's or the app's login agent starts it.
    Installed,
    /// This account's system service runs it while the person is logged out.
    SystemService {
        /// Whether the person turned the system service off in Login Items.
        is_turned_off: bool,
    },
}

/// The steps of the service's registration the install and uninstall commands take.
pub(crate) trait LoginRegistration {
    /// Which registration starts the service at login; fails when it cannot be read.
    fn owner(&self) -> Result<ServiceOwner, ServiceRegistrationError>;

    /// Hold the command line's login registration. Fail if the list cannot be verified.
    fn select_login_agent(&self) -> Result<LoginAgentSelection, ServiceRegistrationError>;

    /// Installs the command line's registration starting `daemon_program`, and answers what that
    /// did; fails with the step that failed.
    fn install(
        &self,
        daemon_program: &Path,
        agent: Option<&LoginAgentSelection>,
    ) -> Result<ServiceInstall, ServiceRegistrationError>;
}

/// Refuses an install or uninstall through `registration` with
/// [`CommandFailure::NotAccountHome`] when `$HOME` is not the account's home, since the account's
/// login session it acts on would then serve a home its service never answers in. Fails too when
/// the home cannot be read.
pub(crate) fn refuse_other_home(registration: ServiceRegistration) -> anyhow::Result<()> {
    let is_account_home = registration.is_account_home().map_err(|failure| {
        registration_failure(failure, "could not read whether HOME is your home folder")
    })?;
    if !is_account_home {
        return Err(CommandFailure::NotAccountHome.into());
    }
    Ok(())
}

/// Reads the registration before changing it, applying the same home refusal as a login agent.
/// Fails if this account's service settings cannot be read.
pub(super) fn read_schedule(schedule: ServiceSchedule) -> anyhow::Result<ScheduledStartup> {
    match schedule.service.read() {
        Err(error)
            if error
                .get_ref()
                .is_some_and(<dyn Error + Send + Sync>::is::<ServiceHomeMismatch>) =>
        {
            Err(CommandFailure::NotAccountHome.into())
        }
        result => result.context("could not read the background service registration"),
    }
}

/// Runs this program with `arguments` as the account through `registration`, on this run's
/// terminal, its standard output to `output`, and answers the exit code it ended with. A Ctrl-C
/// ends only that run, which this one waits out, so the shell's prompt comes back once it has
/// finished. Fails when this program or the account cannot be named or the run cannot start or be
/// waited for, and with `ClientError::Canceled` for a run a Ctrl-C ended.
pub(crate) fn run_as_account(
    registration: ServiceRegistration,
    arguments: impl IntoIterator<Item = impl AsRef<OsStr>>,
    output: Stdio,
) -> anyhow::Result<ExitCode> {
    let program = this_program()?;
    let mut command = registration.account_command(&program).map_err(|failure| {
        registration_failure(failure, "could not name the account to run this program as")
    })?;
    let mut child = command
        .args(arguments)
        .stdout(output)
        .spawn()
        .with_context(|| format!("could not run {} as this account", program.display()))?;
    let status = wait_through_ctrl_c(&mut child).with_context(|| {
        format!(
            "could not wait for {}, run as this account, to end",
            program.display()
        )
    })?;
    ExitCode::of_program_run(status)
}

/// `failure` of a read in the account's home under root's rights, a refused permission read as
/// [`CommandFailure::HomeUnreadable`], whose line says what to do in its place, as on a network
/// home `sudo` cannot read.
pub(crate) fn read_home_refusal(failure: anyhow::Error) -> anyhow::Error {
    let is_permission_refused = failure.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
    });
    if is_permission_refused {
        return CommandFailure::HomeUnreadable.into();
    }
    failure
}

/// `failure` as the run's failure: a step the service manager refused as
/// [`CommandFailure::RegistrationRefused`], with its message as the cause; any other with `doing`
/// as its context.
pub(crate) fn registration_failure(
    failure: ServiceRegistrationError,
    doing: &'static str,
) -> anyhow::Error {
    if matches!(failure, ServiceRegistrationError::Refused { .. }) {
        return CommandFailure::RegistrationRefused(failure).into();
    }
    anyhow::Error::new(failure).context(doing)
}

/// `failure` of a step run as root, behind the administrator password prompt unless the run
/// `runs_as_root`, read for what the person is told.
pub(crate) fn read_root_step_failure(
    failure: ServiceRegistrationError,
    runs_as_root: bool,
) -> RootStepFailure {
    match failure {
        ServiceRegistrationError::Canceled => RootStepFailure::Canceled,
        ServiceRegistrationError::AdministratorRefused {
            number, message, ..
        } => RootStepFailure::NotDone {
            message: if message.is_empty() {
                format!("error {number}")
            } else {
                message
            },
        },
        ServiceRegistrationError::Refused {
            status, message, ..
        } => RootStepFailure::NotDone {
            message: if message.is_empty() {
                status.to_string()
            } else {
                message
            },
        },
        ServiceRegistrationError::Start { source, .. } => {
            let program = if runs_as_root {
                "the shell that runs it as root"
            } else {
                "the administrator password prompt"
            };
            RootStepFailure::NotDone {
                message: format!("{program} could not be started: {source}"),
            }
        }
        failure @ (ServiceRegistrationError::NoHomeFolder
        | ServiceRegistrationError::Account { .. }
        | ServiceRegistrationError::NoInvokingAccount
        | ServiceRegistrationError::Read { .. }
        | ServiceRegistrationError::Write { .. }
        | ServiceRegistrationError::UnknownLoginItemStatus { .. }
        | ServiceRegistrationError::Remove { .. }) => RootStepFailure::Other(failure),
    }
}

/// Which registration starts the service at login, read through `registration`. Fails as
/// [`registration_failure`] turns the read's failure.
pub(crate) fn read_owner(registration: &impl LoginRegistration) -> anyhow::Result<ServiceOwner> {
    registration.owner().map_err(|failure| {
        registration_failure(
            failure,
            "could not read what runs the background service at login",
        )
    })
}

/// Hold the command line's list through every step which could use or replace it.
pub(super) fn select_agent(
    registration: &impl LoginRegistration,
    owner: ServiceOwner,
) -> anyhow::Result<Option<LoginAgentSelection>> {
    (owner == ServiceOwner::CommandLine)
        .then(|| registration.select_login_agent())
        .transpose()
        .map_err(|failure| registration_failure(failure, "could not verify the login registration"))
}

/// Refuse a changed list before affecting the running service.
pub(super) fn verify_agent(agent: Option<&LoginAgentSelection>) -> anyhow::Result<()> {
    if let Some(agent) = agent {
        agent.verify().map_err(|failure| {
            registration_failure(failure, "could not confirm the original login registration")
        })?;
    }
    Ok(())
}

/// Check the held list after a prompt, service drain or keychain operation.
/// Its home may be remote, so keep the command's cancellation worker free.
pub(super) async fn recheck_agent(agent: Option<Arc<LoginAgentSelection>>) -> anyhow::Result<()> {
    if let Some(agent) = agent {
        run_blocking(move || verify_agent(Some(&agent))).await?;
    }
    Ok(())
}

/// Runs a blocking service-manager step. Propagate the step's error or a failed join.
pub(super) async fn run_blocking<T: Send + 'static>(
    step: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(step)
        .await
        .context("a step on the service manager stopped before it answered")?
}

/// Whether the service starts through `registration`: this account's system service first, and
/// whether the person turned it off; else the login agent's owner, and for the command line's own
/// agent whether the person turned it off. Fails as any of these reads does.
pub(crate) fn read_login_start(
    registration: ServiceRegistration,
) -> Result<LoginStart, ServiceRegistrationError> {
    match registration.system_service_owner(None)? {
        SystemServiceOwner::ThisAccount | SystemServiceOwner::ThisAccountOtherProgram => {
            return Ok(LoginStart::SystemService {
                is_turned_off: registration.is_system_service_turned_off()?,
            });
        }
        SystemServiceOwner::NotInstalled | SystemServiceOwner::OtherAccount => {}
    }
    Ok(match registration.owner()? {
        ServiceOwner::None => LoginStart::NotInstalled,
        ServiceOwner::CommandLine if registration.is_turned_off()? => LoginStart::TurnedOff,
        ServiceOwner::CommandLine | ServiceOwner::App => LoginStart::Installed,
    })
}

impl LoginStart {
    /// The status line for this, given whether the service answers.
    pub(crate) const fn line(self, is_answering: bool) -> &'static str {
        match (self, is_answering) {
            (Self::NotInstalled, _) => "The background service is not installed.",
            (Self::Disabled(ScheduledRegistration::LoginTasks), _) => {
                "The background service's login task is turned off."
            }
            (Self::Disabled(ScheduledRegistration::UserService), _) => SERVICE_DISABLED,
            (
                Self::TurnedOff
                | Self::SystemService {
                    is_turned_off: true,
                },
                _,
            ) => TURNED_OFF_IN_LOGIN_ITEMS,
            (Self::Installed, true) => "The background service is running and starts at login.",
            (Self::Installed, false) => {
                "The background service is installed and starts at login, but is not running."
            }
            (
                Self::SystemService {
                    is_turned_off: false,
                },
                true,
            ) => "The background service is running and keeps running while you are logged out.",
            (
                Self::SystemService {
                    is_turned_off: false,
                },
                false,
            ) => {
                "The background service is installed to keep running while you are logged out, \
                 but is not running."
            }
        }
    }

    /// Whether the person turned the registration that starts the service off in Login Items.
    pub(crate) const fn is_turned_off(self) -> bool {
        matches!(
            self,
            Self::TurnedOff
                | Self::SystemService {
                    is_turned_off: true
                }
        )
    }
}

impl LoginRegistration for ServiceRegistration {
    fn owner(&self) -> Result<ServiceOwner, ServiceRegistrationError> {
        ServiceRegistration::owner(self)
    }

    fn install(
        &self,
        daemon_program: &Path,
        agent: Option<&LoginAgentSelection>,
    ) -> Result<ServiceInstall, ServiceRegistrationError> {
        ServiceRegistration::install(self, daemon_program, agent)
    }

    fn select_login_agent(&self) -> Result<LoginAgentSelection, ServiceRegistrationError> {
        ServiceRegistration::select_login_agent(self)
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use rstest::rstest;
    use sidekicks_contracts::daemon::secrets_place::PlaceRecordReadError;

    use super::read_home_refusal;
    use crate::command_context::CommandContext;
    use crate::exit_codes::{ExitCode, ProcessEnding};
    use crate::program::report_failure;

    #[rstest]
    #[case::permission(
        io::ErrorKind::PermissionDenied,
        ExitCode::Configuration,
        "error: sudo cannot read your home folder, as on a network home. Run the command again \
         without sudo while logged in at this Mac."
    )]
    #[case::unrelated_io(
        io::ErrorKind::NotADirectory,
        ExitCode::Software,
        "error: could not read where the secrets are kept: the record of where the secrets are \
         could not be read: a parent is not a directory"
    )]
    fn only_a_nested_permission_refusal_reports_an_unreadable_home(
        #[case] kind: io::ErrorKind,
        #[case] exit: ExitCode,
        #[case] stderr: &str,
    ) {
        let failure = anyhow::Error::new(PlaceRecordReadError::Read(io::Error::new(
            kind,
            "a parent is not a directory",
        )))
        .context("could not read where the secrets are kept");
        let mut context = CommandContext {
            instance: sidekicks_platforms::DaemonInstance::Account,
            stdout: Vec::new(),
            stderr: Vec::new(),
            is_stdout_styled: false,
            is_stderr_styled: false,
        };

        let ending = report_failure(&read_home_refusal(failure), &mut context);

        assert_eq!(ending, ProcessEnding::Exit(exit));
        assert_eq!(context.stdout, b"");
        assert_eq!(context.stderr, format!("{stderr}\n").as_bytes());
    }
}
