//! `sidekicks daemon uninstall`: removes the command line's registration of the background service,
//! the running service stopped first so it writes everything it holds; the data folder stays.
//! Where the app's own registration runs the service, nothing is removed and the person is told
//! where to turn it off. Where this account's system service runs it while the person is logged
//! out, that service is removed and the login agent put back; and where an earlier such uninstall
//! stopped with the secrets still in the system service's files, this run moves them back first.

use std::io::Write;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::Context as _;
use sidekicks_client::daemon_ending::DaemonEndingVerb;
use sidekicks_contracts::daemon::lifecycle::WSL_UNINSTALL_MODE;
use sidekicks_platforms::service::{ScheduledRegistration, ServiceSchedule};
use sidekicks_platforms::{ServiceOwner, ServiceRegistration, SystemServiceOwner, wsl};

use crate::command_context::CommandContext;
use crate::commands::daemon::ending::end_running_daemon;
use crate::commands::daemon::install::system_service::{
    read_system_service_owner, registration_program, write_line,
};
use crate::commands::daemon::registration::{
    read_owner, read_schedule, registration_failure, run_as_account, select_agent, verify_agent,
};
use crate::commands::daemon::uninstall::system_service::{
    are_secrets_in_files, finish_moving_secrets_back, put_agent_back, uninstall_logged_out_service,
};
use crate::commands::data::offline_mode::run_offline_mode;
use crate::connected_command::run_listening_for_ctrl_c;
use crate::daemon_program::daemon_program;
use crate::exit_codes::{CommandFailure, ExitCode};

pub(crate) mod system_service;

/// Removes the background service's registration on this computer through `registration`, and
/// answers 0 with the outcome's line on stdout. The system service's owner and the login agent's
/// are read first: this account's system service is removed as [`uninstall_logged_out_service`]
/// removes it, else the login agent, the secrets moved back first where the record still names the
/// system service's files; the daemon's program is resolved only on the paths that start it.
/// Fails with [`CommandFailure::AppOwnsService`] where the app's registration runs the service, as
/// [`finish_moving_secrets_back`] fails, `ClientError::Canceled` after a Ctrl-C while the service
/// stops, and as the program's resolution, the reads, the service's stop, the removal or the
/// agent's put-back fails, a step the service manager refused as
/// [`CommandFailure::RegistrationRefused`].
pub(crate) fn uninstall<Output: Write, ErrorOutput: Write>(
    registration: ServiceRegistration,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let system_service_owner = read_system_service_owner(&registration, None)?;
    let owner = read_owner(&registration)?;
    let selected = select_agent(&registration, owner)?;
    match system_service_owner {
        SystemServiceOwner::ThisAccount | SystemServiceOwner::ThisAccountOtherProgram => {
            let (program, _) = registration_program(&registration, None)?;
            return uninstall_logged_out_service(&registration, owner, selected, &program, context);
        }
        SystemServiceOwner::NotInstalled | SystemServiceOwner::OtherAccount => {}
    }
    let selected = selected.map(Arc::new);
    if are_secrets_in_files(&registration)? {
        // An uninstall of the system service stopped after its removal. With no agent loaded it
        // is finished here; a loaded agent's service is ended for the move and the agent removed
        // below, as asked.
        let is_agent_loaded = owner != ServiceOwner::None
            && registration.is_agent_loaded().map_err(|failure| {
                registration_failure(failure, "could not read whether the login agent is loaded")
            })?;
        let (program, _) = registration_program(&registration, None)?;
        verify_agent(selected.as_deref())?;
        finish_moving_secrets_back(&registration, &program, is_agent_loaded, selected.clone())?;
        if !is_agent_loaded || owner == ServiceOwner::App {
            let line = put_agent_back(
                &registration,
                owner,
                selected.as_deref(),
                &program,
                &mut context.stderr,
            )
            .context(
                "moved the secrets back into the login keychain, but could not put the login \
                     agent back",
            )?;
            return write_line(context, line);
        }
    }
    if owner == ServiceOwner::App {
        return Err(CommandFailure::AppOwnsService.into());
    }
    let line = if let Some(agent) = selected {
        let agent = Arc::into_inner(agent).context("the login agent is still being checked")?;
        verify_agent(Some(&agent))?;
        // Stopped through the one ending, its flush first, so the removal's own stop finds
        // nothing unwritten; a service not running is already stopped.
        if registration.runs_as_root() {
            let stopped = run_as_account(registration, ["daemon", "stop", "--yes"], Stdio::null())?;
            if stopped != ExitCode::Success {
                return Ok(stopped);
            }
        } else {
            run_listening_for_ctrl_c(async |ctrl_c| {
                end_running_daemon(
                    &sidekicks_platforms::DaemonInstance::Account,
                    DaemonEndingVerb::Stop,
                    "could not stop the background service before removing it",
                    ctrl_c,
                )
                .await
            })?;
        }
        agent.uninstall().map_err(|failure| {
            registration_failure(failure, "could not remove the background service")
        })?;
        "Removed the background service. Your data is kept.\n"
    } else {
        "The background service is not installed.\n"
    };
    write_line(context, line)
}

/// Removes the registration and any distribution runtimes. A retry after a failed cleanup must
/// finish the distributions even when neither task remains.
pub(crate) fn uninstall_scheduled<Output: Write, ErrorOutput: Write>(
    schedule: ServiceSchedule,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let installed = read_schedule(schedule)?;
    if installed.owner == ServiceOwner::None
        && schedule.registration == ScheduledRegistration::UserService
    {
        return write_line(context, "The background service is not installed.\n");
    }
    let program = wsl::CAN_HOST.then(|| daemon_program(None)).transpose()?;
    run_listening_for_ctrl_c(async |ctrl_c| {
        end_running_daemon(
            &context.instance,
            DaemonEndingVerb::Stop,
            "could not stop the background service before removing it",
            ctrl_c,
        )
        .await?;
        tokio::task::spawn_blocking(move || schedule.service.uninstall())
            .await?
            .context("could not remove the background service")?;
        if let Some(program) = program {
            run_offline_mode::<()>(
                &context.instance,
                &program,
                WSL_UNINSTALL_MODE.into_iter().map(Into::into).collect(),
            )
            .await?;
        }
        Ok(())
    })?;
    let line = if installed.owner == ServiceOwner::None {
        "The background service is not installed.\n"
    } else {
        "Removed the background service. Your data is kept.\n"
    };
    write_line(context, line)
}
