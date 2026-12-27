//! The command owns presentation and the existing start path. Every destructive
//! step rechecks which service, installation and process the person selected.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use futures::StreamExt as _;
use garde::Validate as _;
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint, HANDSHAKE_DEADLINE};
use sidekicks_client::daemon_ending::{
    DaemonEndingTerms, end_unanswered_process, finish_idle_restart, open_idle_restart,
};
use sidekicks_client::error::ClientError;
use sidekicks_client::service_update::{DownloadProgress, ServiceUpdate, ready_service};
use sidekicks_contracts::daemon::data::DAEMON_DATA_FOLDER_NAME;
use sidekicks_contracts::daemon::idle_restart::{
    DaemonIdleRestartNotification, DaemonIdleRestartRequest, DaemonWorkInFlight, DaemonWorkTitle,
};
use sidekicks_contracts::process_identity::ProcessIdentity;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_platforms::service::{SERVICE_MISMATCH, packaged_service_update, scheduled_service};
use sidekicks_platforms::wsl::RuntimeLibrary;
use sidekicks_platforms::{
    CtrlCListener, DaemonInstance, EntryIdentity, PinnedProcess, ServiceOwner, entry_identity,
    pin_identified_process, read_verified_helper_arguments, real_path, service_registration,
};
use tokio::time::timeout;

use crate::command_context::CommandContext;
use crate::commands::daemon::registration::read_owner;
use crate::commands::daemon::start::{
    DaemonStart, FreshStart, RepairLine, can_start_login_agent, has_system_service_to_start,
    scheduled_start, start_and_wait,
};
use crate::commands::one_line;
use crate::connected_command::{daemon_endpoint, interruptible, run_listening_for_ctrl_c};
use crate::daemon_program::daemon_program;
use crate::exit_codes::ExitCode;

const GENERAL: &str = "Update the app in Settings › General.";

#[derive(Clone)]
struct Target {
    program: PathBuf,
    owner: ServiceOwner,
}

struct Responder {
    process: PinnedProcess,
    identity: ProcessIdentity,
    version: ReleaseVersion,
    compatible: bool,
}

/// Check a distribution or apply its standalone service release. Refuse an uncertain
/// owner, missing feed, unverified program, interrupted wait or failed restart.
pub(super) fn run(
    check: bool,
    context: &mut CommandContext<impl Write, impl Write>,
) -> anyhow::Result<ExitCode> {
    ensure!(
        context.instance.isolated_home().is_none(),
        "An isolated service cannot update the installed service."
    );
    let _registration = service_registration()
        .map(|owner| owner.hold_registration(false))
        .transpose()?;
    let program = daemon_program(None)?;
    if let Some(instructions) = packaged_service_update(&program)? {
        ensure!(!check, "The installer manages updates. {instructions}");
        writeln!(context.stdout, "{instructions}")?;
        context.stdout.flush()?;
        return Ok(ExitCode::Success);
    }
    let target = Target {
        owner: owner(&program, None)?,
        program,
    };
    let code = run_listening_for_ctrl_c(async |ctrl_c| {
        let progress = &mut context.stderr;
        if !check {
            writeln!(
                progress,
                "Checking for a background service update. {GENERAL}"
            )?;
        }
        let update = interruptible(ctrl_c, async {
            Ok(ServiceUpdate::check(target.program.clone()).await?)
        })
        .await?;
        let Some(update) = update else {
            writeln!(context.stdout, "The background service is up to date.")?;
            return Ok(ExitCode::Success);
        };
        let version = update.version();
        if check {
            writeln!(
                context.stdout,
                "Background service release {version} is available."
            )?;
            return Ok(ExitCode::UpdateAvailable);
        }
        writeln!(
            progress,
            "Downloading background service release {version}…"
        )?;
        let mut last = None;
        let prepared = interruptible(ctrl_c, async {
            Ok(update
                .prepare(|library, step| download_progress(progress, &mut last, library, step))
                .await?)
        })
        .await?;
        let endpoint = daemon_endpoint(&context.instance, ctrl_c).await?;
        let (original, previous) = prepared.original();
        let old = target
            .wait_for_idle(&endpoint, original, ctrl_c, progress)
            .await?;
        // Admission has closed. An output failure or Ctrl-C here must not strand the service.
        let restarting = writeln!(progress, "Restarting the background service…");
        let mut repair = RepairLine::new(progress);
        let install = target.clone();
        let installed = tokio::task::spawn_blocking(move || {
            install.verify(original, None)?;
            prepared
                .install()
                .context("Could not replace the background service")
        })
        .await?;
        let installed = match installed {
            Ok(installed) => installed,
            Err(error) => {
                if old.is_some() {
                    target
                        .start(&endpoint, original, &mut repair)
                        .await
                        .with_context(|| {
                            format!("{error:#}. The previous service did not restart")
                        })?;
                }
                return Err(error);
            }
        };
        let from = old.map_or_else(|| format!("release {previous}"), |v| v.as_str().to_owned());
        match target
            .start(&endpoint, installed.identity(), &mut repair)
            .await
        {
            Ok((new, start)) => {
                restarting?;
                repair.finish()?;
                if let DaemonStart::Started {
                    scope_refused: Some(error),
                } = start
                {
                    writeln!(progress, "The service stops when you log out. {error}")?;
                }
                writeln!(
                    context.stdout,
                    "Updated the background service from {from} to {}.",
                    new.as_str()
                )?;
                Ok(ExitCode::Success)
            }
            Err(error) => {
                let reason = format!("Background service release {version} failed to start");
                let restore = target.clone();
                let restored = tokio::task::spawn_blocking(move || {
                    restore.verify(installed.identity(), None)?;
                    installed
                        .rollback()
                        .context("Could not restore the previous program")
                })
                .await?
                .with_context(|| format!("{reason} ({error:#}). Rollback to {from} failed"))?;
                target
                    .start(&endpoint, restored, &mut repair)
                    .await
                    .with_context(|| {
                        format!("{reason} ({error:#}). Restored {from} but it did not start")
                    })?;
                Err(error.context(format!("{reason}. Restored and restarted {from}")))
            }
        }
    })?;
    context.stdout.flush()?;
    Ok(code)
}

impl Target {
    fn verify(
        &self,
        expected: EntryIdentity,
        responder: Option<&ProcessIdentity>,
    ) -> anyhow::Result<()> {
        ensure!(
            owner(&self.program, responder)? == self.owner
                && entry_identity(&self.program)?.identity == expected,
            SERVICE_MISMATCH
        );
        Ok(())
    }

    async fn responder(
        &self,
        connection: &DaemonConnection,
        image: EntryIdentity,
    ) -> anyhow::Result<Responder> {
        let (status, compatible) = ready_service(connection).await?;
        let target = self.clone();
        tokio::task::spawn_blocking(move || {
            target.verify(image, Some(&status.process_identity))?;
            let data = std::env::home_dir()
                .context("Could not find your home folder.")?
                .join(DAEMON_DATA_FOLDER_NAME);
            ensure!(
                real_path(Path::new(status.data_directory.as_str()))? == real_path(&data)?,
                SERVICE_MISMATCH
            );
            let identity = status.process_identity;
            let process = pin_identified_process(&identity)?.context(SERVICE_MISMATCH)?;
            ensure!(
                read_verified_helper_arguments(&process, &[image])?.is_some(),
                SERVICE_MISMATCH
            );
            Ok(Responder {
                process,
                identity,
                version: status.version,
                compatible,
            })
        })
        .await?
    }

    async fn wait_for_idle(
        &self,
        endpoint: &DaemonEndpoint,
        image: EntryIdentity,
        ctrl_c: &mut CtrlCListener,
        progress: &mut impl Write,
    ) -> anyhow::Result<Option<ReleaseVersion>> {
        let connection = interruptible(ctrl_c, async {
            match DaemonConnection::connect(endpoint.clone()).await {
                Ok(connection) => Ok(Some(connection)),
                Err(error) if error.is_not_listening() => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
        .await?;
        let Some(connection) = connection else {
            return Ok(None);
        };
        let responder = interruptible(ctrl_c, self.responder(&connection, image)).await?;
        ensure!(
            responder.compatible,
            "The running service cannot accept an update from this command."
        );
        let (_, mut events) = interruptible(ctrl_c, async {
            Ok(timeout(
                HANDSHAKE_DEADLINE,
                open_idle_restart(
                    connection.client(),
                    &responder.identity,
                    &DaemonIdleRestartRequest::default(),
                ),
            )
            .await??)
        })
        .await?;
        loop {
            // A delivered Closed already committed the restart. Never lose it
            // to an interrupt observed at the same time.
            let next = tokio::select! {
                biased;
                next = events.next() => next,
                _ = ctrl_c.recv() => return Err(ClientError::Canceled.into()),
            };
            let reply = next.context("The service disconnected before confirming restart.")??;
            let step = serde_json::from_str::<DaemonIdleRestartNotification>(reply.json.get())?;
            step.validate()?;
            match step {
                DaemonIdleRestartNotification::Waiting { waiting_on } => {
                    waiting(progress, waiting_on)?;
                }
                DaemonIdleRestartNotification::Ready {} => {
                    anyhow::bail!("The service did not commit its restart.");
                }
                DaemonIdleRestartNotification::Closed {} => break,
            }
        }
        drop(events);
        connection.close().await;
        finish_idle_restart(&DaemonEndingTerms::default(), responder.process).await?;
        Ok(Some(responder.version))
    }

    async fn start(
        &self,
        endpoint: &DaemonEndpoint,
        image: EntryIdentity,
        line: &mut RepairLine<'_, impl Write>,
    ) -> anyhow::Result<(ReleaseVersion, DaemonStart)> {
        let target = self.clone();
        tokio::task::spawn_blocking(move || target.verify(image, None)).await??;
        let (start, fresh) = start_and_wait(
            &DaemonInstance::Account,
            endpoint.clone(),
            Some(&self.program),
            Some(self.owner),
            HANDSHAKE_DEADLINE,
            |details| line.show(details),
        )
        .await?;
        let (connection, child) = match fresh {
            Some(FreshStart { connection, child }) => (connection, child),
            None => (DaemonConnection::connect(endpoint.clone()).await?, None),
        };
        let ready = self.responder(&connection, image).await;
        connection.close().await;
        let ready = ready?;
        if !ready.compatible
            && let Some(child) = child
        {
            // A manager start or a racing listener gives us no authority to
            // terminate it. Only our still-pinned new child can be withdrawn.
            let responder = ready.process;
            let target = self.clone();
            let launched = tokio::task::spawn_blocking(move || {
                target.verify(image, Some(&ready.identity))?;
                let selected = child.record()?.context(SERVICE_MISMATCH)?;
                let answering = responder.record()?.context(SERVICE_MISMATCH)?;
                ensure!(
                    selected.same_process(&answering)
                        && read_verified_helper_arguments(&child, &[image])?.is_some(),
                    SERVICE_MISMATCH
                );
                Ok::<_, anyhow::Error>(child)
            })
            .await??;
            end_unanswered_process(&DaemonEndingTerms::default(), launched).await?;
        }
        ensure!(
            ready.compatible,
            "The updated service cannot communicate with this command."
        );
        Ok((ready.version, start))
    }
}

fn owner(program: &Path, responder: Option<&ProcessIdentity>) -> anyhow::Result<ServiceOwner> {
    ensure!(
        daemon_program(None)? == program && real_path(program)? == program,
        SERVICE_MISMATCH
    );
    let owner = if let Some(schedule) = scheduled_service() {
        let Some(startup) = scheduled_start(schedule, Some(program))? else {
            return Ok(ServiceOwner::None);
        };
        if startup.owner != ServiceOwner::None
            && let Some(identity) = responder
        {
            startup.process.verify(identity)?;
        }
        startup.owner
    } else if let Some(registration) = service_registration() {
        ensure!(
            !has_system_service_to_start(registration)?,
            "Update the system service through its installer."
        );
        let owner = read_owner(&registration)?;
        can_start_login_agent(registration, Some(program))?;
        owner
    } else {
        ServiceOwner::None
    };
    ensure!(owner != ServiceOwner::App, GENERAL);
    Ok(owner)
}

fn waiting(output: &mut impl Write, work: DaemonWorkInFlight) -> io::Result<()> {
    let mut parts = work
        .titles
        .as_slice()
        .iter()
        .map(|item| match item {
            DaemonWorkTitle::Session { title, .. } => one_line(title.as_str()),
            DaemonWorkTitle::Workflow { title, .. } => one_line(title.as_str()),
        })
        .collect::<Vec<_>>();
    if work.more_count.get() != 0 {
        parts.push(format!("{} more", work.more_count.get()));
    }
    for (count, name) in [
        (
            work.terminal_provider_session_count.get(),
            "terminal conversation",
        ),
        (work.terminal_count.get(), "terminal"),
    ] {
        if count != 0 {
            parts.push(format!(
                "{count} {name}{}",
                if count == 1 { "" } else { "s" }
            ));
        }
    }
    if parts.is_empty() {
        parts.push("work to finish".into());
    }
    writeln!(
        output,
        "Waiting for {}. Press Ctrl-C to cancel.",
        parts.join(", ")
    )
}

fn download_progress(
    output: &mut impl Write,
    last: &mut Option<u64>,
    library: Option<RuntimeLibrary>,
    step: DownloadProgress,
) -> io::Result<()> {
    let download = match library {
        None => "the service",
        Some(RuntimeLibrary::Glibc) => "the WSL runtime for glibc",
        Some(RuntimeLibrary::Musl) => "the WSL runtime for musl",
    };
    match step {
        DownloadProgress::Receiving { bytes, total } => {
            if let Some(size) = total.filter(|size| *size > 0) {
                let percent = (bytes * 100 / size).min(100);
                if *last != Some(percent) {
                    writeln!(output, "Downloading {download}… {percent}%")?;
                    *last = Some(percent);
                }
            } else if library.is_some() && last.is_none() {
                writeln!(output, "Downloading {download}…")?;
                *last = Some(0);
            }
            Ok(())
        }
        DownloadProgress::Verifying => {
            *last = None;
            writeln!(output, "Verifying {download}…")
        }
    }
}
