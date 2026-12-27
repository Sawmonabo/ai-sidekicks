//! `sidekicks daemon install --while-signed-out`: the system service that keeps the background
//! service running while the person is logged out takes the login agent's place. Where this build,
//! the screen or another account rules it out, the command refuses before it prints or changes
//! anything. Otherwise it says the secrets will be kept in files, stops the running service, moves
//! the secrets into their files, unloads the login agent and installs the system service behind
//! one administrator password. A failed takeover restarts the login agent only after confirming
//! that the secrets and provider sign-ins are back in place. Its list is kept until the system
//! service is in place, so putting the agent back loads it again without writing it.
//!
//! Run under `sudo`, as over SSH with no one at the screen, it acts for the account that ran
//! `sudo` and writes nothing in that account's data folder: it refuses while the record there
//! names the login keychain, which root cannot reach, or while a service neither the login agent
//! nor this account's system service runs holds the folder; otherwise it unloads the login agent,
//! which ends its service, and installs the system service directly.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use sidekicks_client::daemon_ending::{DaemonEnd, DaemonEndingVerb};
use sidekicks_client::service_status::is_data_folder_held;
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::secrets_place::{
    PlaceRecord, RegistrationDecision, SECRETS_MOVE_MODE, SecretsMoveDestination,
};
use sidekicks_platforms::{
    CtrlCListener, LoginAgentSelection, ServiceOwner, ServiceRegistration,
    ServiceRegistrationError, Spawner, SystemServiceOwner,
};
use tokio::runtime::Handle;

use self::registration_move::RegistrationMove;
use crate::command_context::CommandContext;
use crate::commands::daemon::ending::end_running_daemon;
use crate::commands::daemon::install::system_service::data_folder_holder::is_system_service_holding;
use crate::commands::daemon::install::wait_for_installed_daemon;
use crate::commands::daemon::registration::{
    LoginRegistration, RootStepFailure, read_home_refusal, read_owner, read_root_step_failure,
    registration_failure,
};
use crate::commands::daemon::secrets_place::read_secrets_place;
use crate::connected_command::run_listening_for_ctrl_c;
use crate::daemon_program::{daemon_program, is_same_program};
use crate::exit_codes::{CommandFailure, ExitCode};

mod data_folder_holder;
mod registration_move;

/// The line printed before anything changes, saying where the secrets will be kept.
const FILES_LINE: &str = "With this on, sign-ins and secrets are kept in files readable by this \
                          account alone, because a service that runs while you are logged out \
                          cannot reach the login keychain.\n";

/// The warning for a service a takeover that then failed stopped, which nothing starts again: one
/// no login agent ran, or the app's agent's, which only the app loads again.
const SERVICE_LEFT_STOPPED_LINE: &str = "warning: the background service was stopped and stays \
                                         stopped. Start it again with sidekicks daemon start.\n";

/// The line for this account's system service already installed, with no login agent beside it.
const ALREADY_INSTALLED_LINE: &str =
    "The background service is already installed to run while you are logged out.\n";

/// The line for the system service installed and answering.
const INSTALLED_LINE: &str =
    "Installed the background service for this Mac. It runs while you are logged out.\n";

/// Why the service that runs while the person is logged out was not installed, in the words the
/// refusal's line ends with.
#[derive(Debug)]
pub(crate) enum LoggedOutServiceRefusal {
    /// This build refuses it, because a check of what macOS withholds from it failed: that cause.
    Probe(&'static str),
    /// This account has no session at the Mac's screen, where the password prompt is drawn.
    NoScreenSession,
    /// Another account on this Mac has the one system service installed.
    OtherAccount,
    /// The secrets are in the login keychain, which a run under `sudo` cannot reach to move them.
    KeychainHoldsSecrets,
    /// The person canceled the administrator password prompt.
    PasswordNotGiven,
    /// macOS did not install it, with its own message.
    NotInstalled {
        /// macOS's message, or what could not be started.
        message: String,
    },
}

/// How the system service's install failed: a refusal the person is told as one, or any other
/// failure.
enum InstallFailure {
    Refused(LoggedOutServiceRefusal),
    Unknown(anyhow::Error),
    Other(anyhow::Error),
}

impl InstallFailure {
    fn with_recovery(self, recovery: anyhow::Result<()>) -> anyhow::Error {
        match self {
            Self::Refused(cause) => refused(cause, recovery),
            Self::Unknown(failure) | Self::Other(failure) => join_put_back(failure, recovery),
        }
    }
}

/// The steps that put the system service in the login agent's place, and what puts them back.
struct Takeover {
    registration: ServiceRegistration,
    agent: Option<Arc<LoginAgentSelection>>,
    owner: ServiceOwner,
    was_agent_loaded: bool,
    program: PathBuf,
    attributed_to_app: bool,
}

/// What the logged-out install found before it changes anything.
enum Goal {
    /// This account's system service already starts this program, with no login agent beside it.
    Holds(ServiceOwner),
    /// The system service is to take the place of what runs the service now.
    Takeover {
        /// Which account's system service is installed, and at which program.
        system_service_owner: SystemServiceOwner,
        /// Which registration starts the service at login.
        owner: ServiceOwner,
        /// Whether the login agent was loaded.
        was_agent_loaded: bool,
    },
}

impl LoggedOutServiceRefusal {
    /// The exit code the refusal ends the run with: 77 for the password not given, 70 for an
    /// install macOS failed, and 78 where something must change first.
    pub(crate) const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Probe(_)
            | Self::NoScreenSession
            | Self::OtherAccount
            | Self::KeychainHoldsSecrets => ExitCode::Configuration,
            Self::PasswordNotGiven => ExitCode::NoPermission,
            Self::NotInstalled { .. } => ExitCode::Software,
        }
    }
}

impl fmt::Display for LoggedOutServiceRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Probe(cause) => formatter.write_str(cause),
            Self::NoScreenSession => formatter.write_str(
                "turning it on needs this account logged in at the Mac's screen. Log in at this \
                 Mac, then run the command again",
            ),
            Self::OtherAccount => formatter.write_str(
                "another account on this Mac already has it on. Run sidekicks daemon uninstall \
                 from that account first",
            ),
            Self::KeychainHoldsSecrets => formatter.write_str(
                "the sign-ins and secrets are in the login keychain. Log in at this Mac once, run \
                 the command there, then it runs while you are logged out",
            ),
            Self::PasswordNotGiven => {
                formatter.write_str("the administrator password was not given")
            }
            Self::NotInstalled { message } => {
                write!(formatter, "macOS did not install it ({message})")
            }
        }
    }
}

/// The steps of the service's registration the logged-out install takes, beside the login
/// agent's, behind one trait so a test can answer for the system's service manager.
pub(crate) trait LoggedOutServiceRegistration: LoginRegistration {
    /// The program in the signed app's agent list, including on reinstall.
    fn app_agent_program(&self) -> io::Result<Option<PathBuf>>;

    /// Which account has the system service installed, and whether it starts `daemon_program`
    /// where one is given; fails when it cannot be read.
    fn system_service_owner(
        &self,
        daemon_program: Option<&Path>,
    ) -> Result<SystemServiceOwner, ServiceRegistrationError>;

    /// Whether the login agent is loaded; fails when it cannot be read.
    fn is_agent_loaded(&self) -> Result<bool, ServiceRegistrationError>;

    /// Unloads the login agent, waiting for its service to exit; fails with the step's refusal.
    fn boot_out_agent(&self) -> Result<(), ServiceRegistrationError>;

    /// Starts the loaded login agent; fails with the step's refusal.
    fn kickstart(&self) -> Result<(), ServiceRegistrationError>;

    /// Loads the command line's own login agent from its kept list, as it is; fails with the
    /// step's refusal.
    fn bootstrap_agent(&self) -> Result<(), ServiceRegistrationError>;

    /// The account's home folder; fails when it cannot be read.
    fn account_home(&self) -> Result<PathBuf, ServiceRegistrationError>;

    /// Whether this run has root's rights, as under `sudo`.
    fn runs_as_root(&self) -> bool;

    /// Hold the command line's login registration. Fail if the list cannot be verified.
    fn select_login_agent(&self) -> Result<LoginAgentSelection, ServiceRegistrationError>;

    /// Installs the system service starting `daemon_program`, attributed to the app when
    /// `is_attributed_to_app`, its root step started on `spawner`'s thread; fails with the step's
    /// cause.
    async fn install_system_service(
        &self,
        spawner: &Spawner,
        daemon_program: &Path,
        is_attributed_to_app: bool,
    ) -> Result<(), sidekicks_platforms::SystemServiceInstallError>;
}

impl LoggedOutServiceRegistration for ServiceRegistration {
    fn app_agent_program(&self) -> io::Result<Option<PathBuf>> {
        ServiceRegistration::app_agent_program(self)
    }

    fn select_login_agent(&self) -> Result<LoginAgentSelection, ServiceRegistrationError> {
        ServiceRegistration::select_login_agent(self)
    }

    fn system_service_owner(
        &self,
        daemon_program: Option<&Path>,
    ) -> Result<SystemServiceOwner, ServiceRegistrationError> {
        ServiceRegistration::system_service_owner(self, daemon_program)
    }

    fn is_agent_loaded(&self) -> Result<bool, ServiceRegistrationError> {
        ServiceRegistration::is_agent_loaded(self)
    }

    fn boot_out_agent(&self) -> Result<(), ServiceRegistrationError> {
        ServiceRegistration::boot_out_agent(self)
    }

    fn kickstart(&self) -> Result<(), ServiceRegistrationError> {
        ServiceRegistration::kickstart(self)
    }

    fn bootstrap_agent(&self) -> Result<(), ServiceRegistrationError> {
        ServiceRegistration::bootstrap_agent(self)
    }

    fn account_home(&self) -> Result<PathBuf, ServiceRegistrationError> {
        ServiceRegistration::account_home(self)
    }

    fn runs_as_root(&self) -> bool {
        ServiceRegistration::runs_as_root(self)
    }

    async fn install_system_service(
        &self,
        spawner: &Spawner,
        daemon_program: &Path,
        is_attributed_to_app: bool,
    ) -> Result<(), sidekicks_platforms::SystemServiceInstallError> {
        ServiceRegistration::install_system_service(
            self,
            spawner,
            daemon_program,
            is_attributed_to_app,
        )
        .await
    }
}

/// Installs the system service that runs the background service while the person is logged out
/// in place of the login agent, through `registration`, the service's program `daemon_path` or
/// the one beside this program, and answers 0 with the outcome's line on stdout; under `sudo` as
/// [`install_as_root`] does. Fails with [`CommandFailure::LoggedOutServiceRefused`] for each cause
/// it refuses, including any failure to undo changes, with the move's refusal when the secrets
/// cannot move; `ClientError::Canceled` after a Ctrl-C while the service stops; and as a read of
/// the registration, the service's stop, the login agent's removal or the wait for the installed
/// service, within `deadline`, fails.
pub(crate) fn install_while_signed_out<Output: Write, ErrorOutput: Write>(
    registration: ServiceRegistration,
    daemon_path: Option<&Path>,
    deadline: Duration,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    if let Some(cause) = registration.system_service_refusal() {
        return Err(refused(LoggedOutServiceRefusal::Probe(cause), Ok(())));
    }
    if registration.runs_as_root() {
        return install_as_root(&registration, daemon_path, context);
    }
    let has_screen_session = registration.has_screen_session().map_err(|failure| {
        registration_failure(failure, "could not read whether anyone is at the screen")
    })?;
    if !has_screen_session {
        return Err(refused(LoggedOutServiceRefusal::NoScreenSession, Ok(())));
    }
    let (program, attributed_to_app) = registration_program(&registration, daemon_path)?;
    let (owner, was_agent_loaded) = match read_goal(&registration, &program)? {
        Goal::Holds(owner) => {
            // A root install or an interrupted wait may have kept the old list.
            if let Some(agent) = select_agent(&registration, owner)? {
                if !is_same_program(agent.program(), &program)? {
                    anyhow::bail!(
                        "The login agent names a different program. Its registration was kept"
                    );
                }
                finish_install(
                    &registration,
                    &program,
                    Some(agent),
                    &mut context.stderr,
                    deadline,
                )?;
            }
            return write_line(context, ALREADY_INSTALLED_LINE);
        }
        Goal::Takeover {
            owner,
            was_agent_loaded,
            ..
        } => (owner, was_agent_loaded),
    };
    let agent = select_agent(&registration, owner)?.map(Arc::new);
    context.stdout.write_all(FILES_LINE.as_bytes())?;
    context.stdout.flush()?;
    let takeover = Takeover {
        registration,
        agent,
        owner,
        was_agent_loaded,
        program,
        attributed_to_app,
    };
    let mut should_suggest_start = false;
    let taken = run_listening_for_ctrl_c(async |ctrl_c| {
        takeover.run(ctrl_c, &mut should_suggest_start).await
    });
    if taken.is_err() && should_suggest_start {
        context
            .stderr
            .write_all(SERVICE_LEFT_STOPPED_LINE.as_bytes())?;
    }
    taken?;
    finish_install(
        &registration,
        &takeover.program,
        takeover
            .agent
            .map(|agent| {
                Arc::try_unwrap(agent).map_err(|_| {
                    anyhow::anyhow!("The login registration is still in use. Its file was kept")
                })
            })
            .transpose()?,
        &mut context.stderr,
        deadline,
    )?;
    write_line(context, INSTALLED_LINE)
}

/// Installs the system service under `sudo`, for the account that ran it, through `registration`
/// and the service's program `daemon_path` or the one beside this program, and answers 0 with the
/// outcome's line on stdout. Writes nothing in the account's data folder and runs no moves mode,
/// so it refuses with [`LoggedOutServiceRefusal::KeychainHoldsSecrets`] while the record there
/// names the login keychain, with [`CommandFailure::HomeUnreadable`] where root cannot
/// read the account's home, and with [`CommandFailure::DataFolderHeld`] while a service neither
/// the login agent nor this account's system service runs holds the folder. Otherwise it unloads
/// the login agent and installs the system service. Root cannot pass the service's account
/// check, so it leaves the old list for a verified login-session install. A failed read,
/// unload or registration is reported with any failure to restore the agent.
fn install_as_root<Output: Write, ErrorOutput: Write>(
    registration: &impl LoggedOutServiceRegistration,
    daemon_path: Option<&Path>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let (program, attributed_to_app) = registration_program(registration, daemon_path)?;
    let Goal::Takeover {
        system_service_owner,
        owner,
        was_agent_loaded,
    } = read_goal(registration, &program)?
    else {
        return write_line(context, ALREADY_INSTALLED_LINE);
    };
    let home = registration
        .account_home()
        .map_err(|failure| registration_failure(failure, "could not read this account's home"))?;
    let place = read_secrets_place(&home).map_err(read_home_refusal)?;
    if place.is_some_and(PlaceRecord::names_operating_system) {
        return Err(refused(
            LoggedOutServiceRefusal::KeychainHoldsSecrets,
            Ok(()),
        ));
    }
    // A loaded agent's service, or this account's system service, holds the lock, and the agent's
    // unload or the install's own unload of the system service frees it; any other holder, a
    // service started by hand among them, refuses the install.
    let data_folder = home.join(DAEMON_DATA_FOLDER_NAME);
    if !was_agent_loaded
        && is_data_folder_held(&data_folder).map_err(|error| read_home_refusal(error.into()))?
        && (system_service_owner == SystemServiceOwner::NotInstalled
            || !is_system_service_holding(&data_folder, None).map_err(read_home_refusal)?)
    {
        return Err(CommandFailure::DataFolderHeld.into());
    }
    let agent = select_agent(registration, owner)?;
    context.stdout.write_all(FILES_LINE.as_bytes())?;
    context.stdout.flush()?;
    verify_agent(agent.as_ref())?;
    if let Err(failure) = registration.boot_out_agent() {
        let put_back = warn_left_stopped(
            &mut context.stderr,
            restore_agent_steps(registration, agent.as_ref(), owner, was_agent_loaded),
        )?;
        return Err(join_put_back(
            registration_failure(failure, "could not unload the login agent"),
            put_back,
        ));
    }
    let installed = run_listening_for_ctrl_c(async |_ctrl_c| {
        let spawner = start_spawner()?;
        Ok(install_system_service(registration, &program, attributed_to_app, &spawner).await)
    })
    .unwrap_or_else(|failure| Err(InstallFailure::Other(failure)));
    if let Err(failure) = installed {
        if let InstallFailure::Unknown(error) = failure {
            return Err(error);
        }
        let put_back = warn_left_stopped(
            &mut context.stderr,
            restore_agent_steps(registration, agent.as_ref(), owner, was_agent_loaded),
        )?;
        return Err(failure.with_recovery(put_back));
    }
    write_line(context, INSTALLED_LINE)
}

/// Select before the agent is unloaded. A reinstall retains the app's
/// attribution even when the login agent was removed after takeover.
pub(crate) fn registration_program(
    registration: &impl LoggedOutServiceRegistration,
    requested: Option<&Path>,
) -> anyhow::Result<(PathBuf, bool)> {
    let Some(app) = registration
        .app_agent_program()
        .context("could not verify the app's background service")?
    else {
        return Ok((daemon_program(requested)?, false));
    };
    if let Some(requested) = requested
        && !is_same_program(&app, &daemon_program(Some(requested))?)?
    {
        return Err(CommandFailure::AgentRunsOtherProgram.into());
    }
    Ok((app, true))
}

/// Whether the system service already runs `program` for this account through `registration`,
/// else what it is to replace. Fails with [`LoggedOutServiceRefusal::OtherAccount`] when another
/// account has it installed, and as the registration's reads fail.
fn read_goal(
    registration: &impl LoggedOutServiceRegistration,
    program: &Path,
) -> anyhow::Result<Goal> {
    let system_service_owner = read_system_service_owner(registration, Some(program))?;
    if system_service_owner == SystemServiceOwner::OtherAccount {
        return Err(refused(LoggedOutServiceRefusal::OtherAccount, Ok(())));
    }
    let owner = read_owner(registration)?;
    // A run whose home is not the account's own reads no agent, so it leaves the account's alone.
    let was_agent_loaded = owner != ServiceOwner::None
        && registration.is_agent_loaded().map_err(|failure| {
            registration_failure(failure, "could not read whether the login agent is loaded")
        })?;
    if system_service_owner == SystemServiceOwner::ThisAccount && !was_agent_loaded {
        return Ok(Goal::Holds(owner));
    }
    Ok(Goal::Takeover {
        system_service_owner,
        owner,
        was_agent_loaded,
    })
}

/// Which account has the system service installed, read through `registration`, and for this
/// account whether it starts `daemon_program` where one is given. Fails as
/// [`registration_failure`] turns the read's failure.
pub(crate) fn read_system_service_owner(
    registration: &impl LoggedOutServiceRegistration,
    daemon_program: Option<&Path>,
) -> anyhow::Result<SystemServiceOwner> {
    registration
        .system_service_owner(daemon_program)
        .map_err(|failure| {
            registration_failure(
                failure,
                "could not read which account runs the background service while logged out",
            )
        })
}

// Only the command line's list belongs to this takeover. Keep its original
// handles across the credential move, the prompt and the startup wait.
fn select_agent(
    registration: &impl LoggedOutServiceRegistration,
    owner: ServiceOwner,
) -> anyhow::Result<Option<LoginAgentSelection>> {
    (owner == ServiceOwner::CommandLine)
        .then(|| registration.select_login_agent())
        .transpose()
        .map_err(|failure| registration_failure(failure, "could not verify the login registration"))
}

fn verify_agent(agent: Option<&LoginAgentSelection>) -> anyhow::Result<()> {
    if let Some(agent) = agent {
        agent.verify().map_err(|failure| {
            registration_failure(failure, "could not confirm the original login registration")
        })?;
    }
    Ok(())
}

/// Wait for the first answer. A login or manual service can also answer the socket,
/// so require this program's system service to hold the folder before deleting the list.
/// Keep the old list on any uncertainty about the service or the prior registration.
fn finish_install(
    registration: &impl LoggedOutServiceRegistration,
    program: &Path,
    agent: Option<LoginAgentSelection>,
    stderr: &mut impl Write,
    deadline: Duration,
) -> anyhow::Result<()> {
    wait_for_installed_daemon(stderr, deadline, None)?;
    let home = registration
        .account_home()
        .map_err(|failure| registration_failure(failure, "could not read this account's home"))?;
    let data = home.join(DAEMON_DATA_FOLDER_NAME);
    let goal = read_goal(registration, program)?;
    if !matches!(goal, Goal::Holds(_))
        || !is_data_folder_held(&data)?
        || !is_system_service_holding(&data, Some(program))?
    {
        anyhow::bail!("Could not confirm that the installed system service is running");
    }
    let Some(agent) = agent else {
        return Ok(());
    };
    if !matches!(goal, Goal::Holds(ServiceOwner::CommandLine)) {
        anyhow::bail!("The login agent changed during installation. Its registration was kept");
    }
    agent.retire().map_err(|failure| {
        registration_failure(
            failure,
            "could not remove the login agent the service replaced",
        )
    })
}

/// Writes `line` on stdout and answers 0.
pub(crate) fn write_line<Output: Write, ErrorOutput: Write>(
    context: &mut CommandContext<Output, ErrorOutput>,
    line: &str,
) -> anyhow::Result<ExitCode> {
    context.stdout.write_all(line.as_bytes())?;
    context.stdout.flush()?;
    Ok(ExitCode::Success)
}

impl Takeover {
    /// Stops the running service, moves the secrets into their files, unloads the login agent and
    /// installs the system service. On failure, suggest a manual start only if the service
    /// stays stopped and its secrets and sign-ins are back in place.
    async fn run(
        &self,
        ctrl_c: &mut CtrlCListener,
        should_suggest_start: &mut bool,
    ) -> anyhow::Result<()> {
        let spawner = start_spawner()?;
        let ended = end_running_daemon(
            &sidekicks_platforms::DaemonInstance::Account,
            DaemonEndingVerb::Stop,
            "could not stop the background service before replacing it",
            ctrl_c,
        )
        .await?;
        let moving = match RegistrationMove::start(&self.program, &spawner).await {
            Ok(moving) => moving,
            Err(InstallFailure::Unknown(failure)) => {
                return Err(failure.context(
                    "Keep the background service stopped until the sign-ins and secrets are \
                     back in place",
                ));
            }
            Err(failure) => {
                return Err(
                    failure.with_recovery(self.restore_agent(ended, should_suggest_start).await)
                );
            }
        };
        match self.register(&spawner).await {
            Ok(()) => moving.finish(RegistrationDecision::Commit).await.context(
                "The system service was installed, but the credential move could not be confirmed",
            ),
            Err(InstallFailure::Unknown(error)) => {
                // A failed wait may hide a successful bootstrap. Closing the pipe leaves
                // the direction intact for the next start without authorizing rollback.
                Err(join_put_back(error, moving.abandon().await))
            }
            Err(failure) => {
                let recovery = match moving.finish(RegistrationDecision::RollBack).await {
                    Ok(()) => self.restore_agent(ended, should_suggest_start).await,
                    Err(error) => Err(error.context(
                        "Keep the background service stopped. The sign-ins and secrets could \
                         not be put back",
                    )),
                };
                Err(failure.with_recovery(recovery))
            }
        }
    }

    async fn register(&self, spawner: &Spawner) -> Result<(), InstallFailure> {
        if self.owner != ServiceOwner::None {
            let registration = self.registration;
            let agent = self.agent.clone();
            run_blocking(move || {
                verify_agent(agent.as_deref())?;
                registration.boot_out_agent().map_err(|failure| {
                    registration_failure(failure, "could not unload the login agent")
                })
            })
            .await
            .map_err(InstallFailure::Other)?;
        }
        install_system_service(
            &self.registration,
            &self.program,
            self.attributed_to_app,
            spawner,
        )
        .await
    }

    /// Starts the login agent again where it was loaded, as [`restore_agent_steps`] does, and
    /// suggests a manual start where its service stays stopped. Fails as the service
    /// manager does.
    async fn restore_agent(
        &self,
        ended: DaemonEnd,
        should_suggest_start: &mut bool,
    ) -> anyhow::Result<()> {
        let registration = self.registration;
        let owner = self.owner;
        let was_agent_loaded = self.was_agent_loaded;
        let agent = self.agent.clone();
        let is_left_stopped = run_blocking(move || {
            restore_agent_steps(&registration, agent.as_deref(), owner, was_agent_loaded)
        })
        .await?;
        *should_suggest_start =
            is_left_stopped || (!was_agent_loaded && ended != DaemonEnd::NotRunning);
        Ok(())
    }
}

fn start_spawner() -> anyhow::Result<Spawner> {
    Spawner::new(Handle::current()).context("could not start the thread for service installation")
}

/// Installs the system service starting `program` through `registration`, behind the
/// administrator password unless the run has root's rights, retaining the selected program's
/// app attribution, from a spawner thread that ends with the step. Fails with the
/// refusal the person is told, or any other failure.
async fn install_system_service(
    registration: &impl LoggedOutServiceRegistration,
    program: &Path,
    attributed_to_app: bool,
    spawner: &Spawner,
) -> Result<(), InstallFailure> {
    let installed = registration
        .install_system_service(spawner, program, attributed_to_app)
        .await;
    let failure = match installed {
        Ok(()) => return Ok(()),
        Err(sidekicks_platforms::SystemServiceInstallError::Unchanged(failure)) => failure,
        Err(sidekicks_platforms::SystemServiceInstallError::Unresolved(failure)) => {
            return Err(InstallFailure::Unknown(
                anyhow::Error::new(failure).context(
                    "Could not confirm whether the system service was installed. Check its \
                     status before starting another service",
                ),
            ));
        }
    };
    Err(
        match read_root_step_failure(failure, registration.runs_as_root()) {
            RootStepFailure::Canceled => {
                InstallFailure::Refused(LoggedOutServiceRefusal::PasswordNotGiven)
            }
            RootStepFailure::NotDone { message } => {
                InstallFailure::Refused(LoggedOutServiceRefusal::NotInstalled { message })
            }
            RootStepFailure::Other(failure) => InstallFailure::Other(registration_failure(
                failure,
                "could not install the background service to run while you are logged out",
            )),
        },
    )
}

/// Starts the login agent again through `registration` where it `was_agent_loaded`: started where
/// it is still loaded, and the command line's own kept list loaded again as it is for a
/// `CommandLine` `owner` where it was unloaded, since the unload leaves the list on disk. Answers
/// whether its service stays stopped: the app's agent, once unloaded, is loaded again only by the
/// app at its next start or the next login. Fails as the service manager does.
fn restore_agent_steps(
    registration: &impl LoggedOutServiceRegistration,
    agent: Option<&LoginAgentSelection>,
    owner: ServiceOwner,
    was_agent_loaded: bool,
) -> anyhow::Result<bool> {
    if !was_agent_loaded {
        return Ok(false);
    }
    let is_loaded = registration.is_agent_loaded().map_err(|failure| {
        registration_failure(failure, "could not read whether the login agent is loaded")
    })?;
    verify_agent(agent)?;
    if is_loaded {
        registration.kickstart().map_err(|failure| {
            registration_failure(failure, "could not start the login agent again")
        })?;
        return Ok(false);
    }
    match owner {
        ServiceOwner::CommandLine => {
            registration.bootstrap_agent().map_err(|failure| {
                registration_failure(failure, "could not load the login agent again")
            })?;
            Ok(false)
        }
        ServiceOwner::App | ServiceOwner::None => Ok(true),
    }
}

/// `put_back`'s outcome, with the warning that the service stays stopped written on `stderr` where
/// the put-back left it stopped. Fails as the write does.
fn warn_left_stopped(
    stderr: &mut impl Write,
    put_back: anyhow::Result<bool>,
) -> io::Result<anyhow::Result<()>> {
    if matches!(put_back, Ok(true)) {
        stderr.write_all(SERVICE_LEFT_STOPPED_LINE.as_bytes())?;
    }
    Ok(put_back.map(|_is_left_stopped| ()))
}

/// The refusal for `cause`, carrying the failure of `put_back` where putting back failed.
fn refused(cause: LoggedOutServiceRefusal, put_back: anyhow::Result<()>) -> anyhow::Error {
    CommandFailure::LoggedOutServiceRefused {
        cause,
        put_back_failure: put_back.err().map(Into::into),
    }
    .into()
}

/// `failure`, with the failure of `put_back` above it where putting back failed, so the run still
/// ends with `failure`'s exit code.
fn join_put_back(failure: anyhow::Error, put_back: anyhow::Result<()>) -> anyhow::Error {
    match put_back {
        Ok(()) => failure,
        Err(put_back) => failure.context(format!(
            "could not put back what the command changed ({put_back:#}), after this failure"
        )),
    }
}

/// The moves mode's arguments that take the secrets to `destination`.
pub(crate) fn secrets_move_arguments(destination: SecretsMoveDestination) -> Vec<OsString> {
    SECRETS_MOVE_MODE
        .into_iter()
        .chain([destination.word()])
        .map(OsString::from)
        .collect()
}

/// Runs `step`, which blocks on the service manager, on a blocking thread.
async fn run_blocking<T: Send + 'static>(
    step: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(step)
        .await
        .context("a step on the service manager stopped before it answered")?
}

#[cfg(test)]
mod tests;
