//! The `daemon` commands, which read and drive the background service itself. Its install and
//! uninstall join them only on a system whose service manager registers the service, and refuse
//! under a `HOME` other than the account's own. Under `sudo`, root starts this account's system
//! service, and every other command that reaches the service runs again as the account.

use std::ffi::OsString;
use std::io::Write;
use std::process::Stdio;

use clap::Subcommand;
use sidekicks_client::daemon_connection::HANDSHAKE_DEADLINE;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::daemon::lifecycle::DaemonDistributionStart;
use sidekicks_contracts::jsonrpc::message::ConnectionUnavailableReason;
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_platforms::service::{ScheduledRegistration, ServiceSchedule, scheduled_service};
use sidekicks_platforms::wsl::GuestCli;
use sidekicks_platforms::{ServiceRegistration, service_registration};

use crate::command_context::CommandContext;
use crate::commands::daemon::install::{InstallArgs, install, wait_for_installed_daemon};
use crate::commands::daemon::registration::{read_home_refusal, refuse_other_home, run_as_account};
use crate::commands::daemon::restart::{RestartArgs, restart, restart_system_service};
use crate::commands::daemon::start::{
    STARTED_LINE, StartArgs, has_system_service_to_start, start_and_report, start_system_service,
};
use crate::commands::daemon::status::{StatusArgs, show_status};
use crate::commands::daemon::stop::{StopArgs, stop};
use crate::commands::daemon::uninstall::uninstall;
use crate::connected_command::{MissingGateway, run_connected, start_terminal_bridge};
use crate::exit_codes::ExitCode;

mod ending;
pub(crate) mod install;
pub(crate) mod registration;
mod restart;
mod secrets_place;
pub(crate) mod service_status;
pub(crate) mod start;
pub(crate) mod status;
mod stop;
pub(crate) mod uninstall;
mod update;

/// The `daemon` commands.
#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Wake the distribution's terminal endpoint through the Windows CLI.
    #[command(hide = true)]
    Bridge {
        /// Distribution to wake on Windows. Omit when starting the bridge from the guest.
        #[arg(long, value_parser = parse_distribution, help = None)]
        distribution: Option<DistroName>,
    },
    /// Stop the background service and start it again, asking first.
    Restart(RestartArgs),
    /// Start the background service unless it is running, and wait until it answers.
    Start(StartArgs),
    /// Show whether the background service is running, and how it stands.
    Status(StatusArgs),
    /// Stop the background service, asking first.
    Stop(StopArgs),
    /// Update the background service or stage the app that owns it.
    Update {
        /// Report availability without downloading or applying an update.
        #[arg(long)]
        check: bool,
    },
    /// A command over this system's registration of the service, which the program's arguments
    /// offer only where there is one.
    #[command(skip)]
    Registration(ServiceManager, ServiceRegistrationCommand),
}

impl DaemonCommand {
    /// Rebuild commands with a program option from the parsed fields so either
    /// spelling of the option names the same file in Windows. Fails on translation.
    pub(crate) async fn host_arguments(
        &self,
        guest: GuestCli,
        original: &[OsString],
    ) -> anyhow::Result<Vec<OsString>> {
        let mut arguments = vec![OsString::from("daemon")];
        let (path, timeout) = match self {
            Self::Registration(_, ServiceRegistrationCommand::Install(install)) => {
                arguments.push("install".into());
                if install.while_signed_out {
                    arguments.push("--while-signed-out".into());
                }
                (&install.daemon_path, install.timeout)
            }
            Self::Start(start) => {
                arguments.push("start".into());
                (&start.daemon_path, start.timeout)
            }
            Self::Restart(restart) => {
                arguments.push("restart".into());
                if restart.confirmation.yes {
                    arguments.push("--yes".into());
                }
                (&restart.start.daemon_path, restart.start.timeout)
            }
            Self::Bridge { .. }
            | Self::Status(_)
            | Self::Stop(_)
            | Self::Update { .. }
            | Self::Registration(
                _,
                ServiceRegistrationCommand::Uninstall
                | ServiceRegistrationCommand::WaitForLoginAgent,
            ) => return Ok(original.to_vec()),
        };
        if let Some(path) = path {
            arguments.push("--daemon-path".into());
            arguments.push(guest.service_path(path).await?.into_os_string());
        }
        if let Some(timeout) = timeout {
            arguments.push(format!("--timeout={timeout}").into());
        }
        Ok(arguments)
    }
}

fn parse_distribution(name: &str) -> Result<DistroName, &'static str> {
    DistroName::new(name.to_owned()).ok_or("The distribution name is invalid.")
}

/// How this computer registers the account service.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ServiceManager {
    /// The system's service manager owns login agents and system services.
    LoginAgent(ServiceRegistration),
    /// The scheduler owns the account service.
    Scheduled(ServiceSchedule),
}

impl ServiceManager {
    /// This computer's registration mechanism, when it has one.
    pub(crate) fn local() -> Option<Self> {
        service_registration()
            .map(Self::LoginAgent)
            .or_else(|| scheduled_service().map(Self::Scheduled))
    }

    /// Whether the install offers running after logout as an extra option.
    pub(crate) fn offers_signed_out_install(self) -> bool {
        match self {
            Self::LoginAgent(_) => true,
            Self::Scheduled(schedule) => schedule.registration == ScheduledRegistration::LoginTasks,
        }
    }
}

/// The `daemon` commands over the service's registration with the system's service manager.
#[derive(Debug, Subcommand)]
pub(crate) enum ServiceRegistrationCommand {
    /// Register the background service to start at login, and start it.
    Install(InstallArgs),
    /// Stop the background service and remove its start at login; your data is kept.
    Uninstall,
    /// The account-only handshake after a system service uninstall under sudo.
    #[command(hide = true)]
    WaitForLoginAgent,
}

/// Runs a `daemon` command and answers its exit code; under root's rights, as under `sudo`, a
/// start or restart of this account's system service runs as root, which alone can start it, and
/// any other command that reaches the running service runs again as the account, since the service
/// answers its own account alone. Fails as the command does.
pub(crate) fn run_daemon_command<Output: Write, ErrorOutput: Write>(
    command: &DaemonCommand,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let root_registration = if context.instance.isolated_home().is_none() {
        service_registration().filter(ServiceRegistration::runs_as_root)
    } else {
        None
    };
    match command {
        DaemonCommand::Bridge { distribution } => {
            if let Some(distribution) = distribution {
                let place = WslPlace {
                    distro: distribution.clone(),
                };
                let started = run_connected(
                    &context.instance,
                    None,
                    MissingGateway::Start,
                    async |connection, cancel| {
                        connection
                            .client()
                            .call_until::<DaemonDistributionStart>(&place, cancel)
                            .await?;
                        Ok(ExitCode::Success)
                    },
                );
                match started {
                    Err(error)
                        if error
                            .downcast_ref::<ClientError>()
                            .is_some_and(ClientError::is_not_listening) =>
                    {
                        // Only this result lets a guest ask Windows to start the service.
                        serde_json::to_writer(
                            &mut context.stdout,
                            &ConnectionUnavailableReason::NotListening,
                        )?;
                        context.stdout.flush()?;
                        Ok(ExitCode::Unavailable)
                    }
                    result => result,
                }
            } else if context.instance.isolated_home().is_some() {
                anyhow::bail!("An isolated terminal cannot start the account's service.")
            } else {
                let guest = guest.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Only the CLI installed by Windows can start this terminal bridge."
                    )
                })?;
                start_terminal_bridge(guest)
            }
        }
        DaemonCommand::Restart(args) => match root_registration {
            Some(registration) if has_system_service_to_start(registration)? => {
                restart_system_service(args, registration, context)
            }
            Some(registration) => run_again_as_account(registration),
            None => restart(args, context),
        },
        DaemonCommand::Start(args) => match root_registration {
            Some(registration) if has_system_service_to_start(registration)? => {
                start_system_service(args, registration, context)
            }
            Some(registration) => run_again_as_account(registration),
            None => start_and_report(args, STARTED_LINE, context),
        },
        DaemonCommand::Status(args) => match root_registration {
            Some(registration) => run_again_as_account(registration),
            None => show_status(args, guest, context),
        },
        DaemonCommand::Stop(args) => match root_registration {
            Some(registration) => run_again_as_account(registration),
            None => stop(args, context),
        },
        DaemonCommand::Update { check } => match root_registration {
            Some(registration) => run_again_as_account(registration),
            None => update::update(*check, context),
        },
        DaemonCommand::Registration(ServiceManager::Scheduled(tasks), command) => match command {
            ServiceRegistrationCommand::Install(args) => {
                install::install_scheduled(args, *tasks, context)
            }
            ServiceRegistrationCommand::Uninstall => {
                uninstall::uninstall_scheduled(*tasks, context)
            }
            ServiceRegistrationCommand::WaitForLoginAgent => Ok(ExitCode::Usage),
        },
        DaemonCommand::Registration(ServiceManager::LoginAgent(registration), command) => {
            refuse_other_home(*registration)?;
            let hold = || {
                registration.hold_registration(false).map_err(|error| {
                    if registration.runs_as_root() {
                        read_home_refusal(error.into())
                    } else {
                        anyhow::Error::new(error)
                    }
                })
            };
            match command {
                ServiceRegistrationCommand::Install(args) => {
                    if registration.runs_as_root() && !args.while_signed_out {
                        return run_again_as_account(*registration);
                    }
                    let _hold = hold()?;
                    install(args, *registration, context)
                }
                ServiceRegistrationCommand::Uninstall => {
                    let _hold = hold()?;
                    uninstall(*registration, context)
                }
                ServiceRegistrationCommand::WaitForLoginAgent => {
                    // The root process holds the registration and already started the agent.
                    if registration.runs_as_root() {
                        return Ok(ExitCode::Usage);
                    }
                    wait_for_installed_daemon(&mut context.stderr, HANDSHAKE_DEADLINE, None)?;
                    Ok(ExitCode::Success)
                }
            }
        }
    }
}

/// Runs this program again with this run's own arguments as the account through `registration`,
/// on this run's terminal, and answers the exit code it ended with. Fails as [`run_as_account`]
/// does.
fn run_again_as_account(registration: ServiceRegistration) -> anyhow::Result<ExitCode> {
    run_as_account(registration, std::env::args_os().skip(1), Stdio::inherit())
}
