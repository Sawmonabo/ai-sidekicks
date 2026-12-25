//! The task that moves one service's state: it reads one event at a time, hands it to the
//! transition table and carries out every action the table answers before it reads the next.
//! What an action starts runs in a task of its own and reports back as an event under its ticket,
//! parking any connection or process it made for the runner to adopt or tear down.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_TERMINAL_DRAIN_MS;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::{ProcessExit, ProcessExitAfterSilence};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, run_until};
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;
use sidekicks_std::output_tail::OutputTail;
use sidekicks_std::retry::jitter::draw_jitter_sample;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::service::home::CodexServiceKind;
use crate::service::socket_link::{clear_ended_socket_link, is_listening};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::drain::drain_lasting_service;
use crate::service::supervisor::own_record::{EarlierRecordFile, retire_own_record};
use crate::service::supervisor::reconnect::reconnect_wait;
use crate::service::supervisor::refusals::SharedCodexError;
use crate::service::supervisor::start::lasting_launch::connect;
use crate::service::supervisor::start::{
    CodexServiceProcess, StartedService, TerminalVacancy, read_codex_loaded_threads,
    read_service_version, start_codex_service,
};
use crate::service::supervisor::transition::SERVICE_SILENCE_LIMIT;
use crate::service::supervisor::transition::action::{LastingServiceEnd, SupervisorAction};
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::threads::CodexServiceThreads;
use crate::service::trust::terminal_restart_owed;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::{CodexTeardownStep, CodexTransportDiagnostic};
use crate::transport::socket::CodexSocketWait;

/// How long the daemon's own service has to stop before it is killed, as long as the daemon
/// gives every child at its own stop.
pub(in crate::service) const SERVICE_STOP_GRACE: Duration =
    Duration::from_millis(DAEMON_STOP_TERMINAL_DRAIN_MS);

/// What a stop held to the daemon's stop deadline keeps back from its grace, so a service killed
/// at the grace's end is reaped and its record removed before the deadline cuts the stop.
const KILL_REAP_SHARE: Duration = Duration::from_millis(500);

/// One event for the runner, with what its outcome parked for the runner to adopt or tear down.
pub(super) struct RunnerInput {
    event: SupervisorEvent,
    // What the outcome parked, under its ticket.
    parked: Option<(u64, Parked)>,
    exit: Option<ProcessExit>,
    // Both locks guarding a terminal vacancy through the following start.
    vacancy: Option<TerminalVacancy>,
    // The daemon's stop deadline, carried by the shutdown alone.
    deadline: Option<tokio::time::Instant>,
}

/// What an outcome left for the runner, under its ticket.
enum Parked {
    Started(StartedService, OwnedMutexGuard<()>),
    Failed {
        starting: OwnedMutexGuard<()>,
        process: Option<CodexServiceProcess>,
        // The name to put back once `process` is stopped.
        earlier_record_file: Option<EarlierRecordFile>,
    },
    Dialed {
        connection: Arc<CodexAppServerConnection>,
        version: Option<SpawnedProviderVersionReading>,
        is_restart_owed: bool,
    },
}

/// The task that moves one service's state and carries out each answer whole. It holds no sender
/// of its own input, so it ends once the service is let go of.
pub(super) struct ServiceRunner {
    service: Weak<CodexService>,
    inputs: mpsc::UnboundedReceiver<RunnerInput>,
    // When the oldest frame the service's thread index holds falls due.
    held_frame_expiry: watch::Receiver<Option<tokio::time::Instant>>,
    parked: HashMap<u64, Parked>,
    // A retry cannot adopt a failed predecessor's process while its teardown still owns it.
    starting: Arc<AsyncMutex<()>>,
    process: Option<CodexServiceProcess>,
    // Stands down the start, redial or wait under way.
    pending: CancellationToken,
    // Stands down the silence watch running.
    silence: CancellationToken,
    // How the process last ended, until the exit is reported.
    last_exit: Option<ProcessExit>,
    // The vacancy carried by an input for the start it leads to.
    vacancy: Option<TerminalVacancy>,
    // The first stop deadline an input carried, which bounds every stop for the runner's life,
    // since the shutdown is for good.
    stop_deadline: Option<tokio::time::Instant>,
}

impl RunnerInput {
    /// An event that parks nothing.
    pub(super) fn event(event: SupervisorEvent) -> Self {
        Self {
            event,
            parked: None,
            exit: None,
            vacancy: None,
            deadline: None,
        }
    }

    /// The daemon's stop or restart, every stop of the service from then on ending by `deadline`.
    pub(super) fn shutdown(intent: DaemonStopIntent, deadline: tokio::time::Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..Self::event(SupervisorEvent::Shutdown { intent })
        }
    }
}

/// The grace of a service's stop that must end by the daemon's stop `deadline`: what is left of it
/// less the kill's reap share.
pub(super) fn stop_grace_by(deadline: tokio::time::Instant) -> Duration {
    deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .saturating_sub(KILL_REAP_SHARE)
}

impl ServiceRunner {
    /// A runner for `service`, reading `inputs`, which reports the frames its thread index held
    /// past their timeout when `held_frame_expiry` falls due.
    pub(super) fn new(
        service: Weak<CodexService>,
        inputs: mpsc::UnboundedReceiver<RunnerInput>,
        held_frame_expiry: watch::Receiver<Option<tokio::time::Instant>>,
    ) -> Self {
        Self {
            service,
            inputs,
            held_frame_expiry,
            parked: HashMap::new(),
            starting: Arc::default(),
            process: None,
            pending: CancellationToken::new(),
            silence: CancellationToken::new(),
            last_exit: None,
            vacancy: None,
            stop_deadline: None,
        }
    }

    /// Runs until the service is let go of: each event in turn, and between them the report of
    /// the held frames that fell due, re-armed whenever the oldest held frame changes.
    pub(super) async fn run(mut self) {
        loop {
            let held_frame_due = *self.held_frame_expiry.borrow_and_update();
            let input = tokio::select! {
                input = self.inputs.recv() => input,
                changed = self.held_frame_expiry.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                () = tokio::time::sleep_until(
                    held_frame_due.unwrap_or_else(tokio::time::Instant::now),
                ), if held_frame_due.is_some() => {
                    let Some(service) = self.service.upgrade() else {
                        return;
                    };
                    let now = tokio::time::Instant::now();
                    CodexServiceThreads::report_expired(&service.threads, now);
                    continue;
                }
            };
            let Some(input) = input else {
                return;
            };
            let Some(service) = self.service.upgrade() else {
                return;
            };
            let RunnerInput {
                mut event,
                parked,
                exit,
                vacancy,
                deadline,
            } = input;
            if let Some((ticket, parked)) = parked {
                self.parked.insert(ticket, parked);
            }
            if exit.is_some() {
                self.last_exit = exit;
            }
            self.vacancy = vacancy;
            self.stop_deadline = self.stop_deadline.or(deadline);
            self.read_process_gone(&mut event).await;
            let actions = service.lock_supervision().transition(event);
            for action in actions {
                self.carry_out(&service, action).await;
            }
            // A lock no start took is let go of with its event.
            self.vacancy = None;
        }
    }

    // A lasting service a former daemon started has no exit to wait on, so a drop or a failed
    // redial reads whether its pinned process is gone.
    async fn read_process_gone(&mut self, event: &mut SupervisorEvent) {
        let (SupervisorEvent::Dropped {
            is_unwaited_process_gone,
            ..
        }
        | SupervisorEvent::ReconnectFailed {
            is_unwaited_process_gone,
            ..
        }) = event
        else {
            return;
        };
        if let Some(CodexServiceProcess::Lasting { service, .. }) = &self.process
            && service.exited().is_none()
        {
            match service.has_ended().await {
                Ok(true) => *is_unwaited_process_gone = true,
                Ok(false) => {}
                Err(error) => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether the Codex terminal service is still running could not be read"
                ),
            }
        }
    }

    async fn carry_out(&mut self, service: &Arc<CodexService>, action: SupervisorAction) {
        match action {
            SupervisorAction::Launch { launch } => self.launch(service, launch),
            SupervisorAction::AdoptStart { launch } => self.adopt_start(service, launch),
            SupervisorAction::AdoptDial { dial } => self.adopt_dial(service, dial),
            SupervisorAction::TearDown { ticket, end } => self.tear_down(service, ticket, end),
            SupervisorAction::Disconnect { is_process_gone } => {
                self.disconnect(service, is_process_gone);
                if is_process_gone && self.vacancy.is_none() {
                    clear_home_socket_link(service, service.physical_socket(), self.stop_deadline)
                        .await;
                }
            }
            SupervisorAction::Dial { dial, attempt } => self.dial(service, dial, attempt),
            SupervisorAction::WaitToRestart { ticket, wait } => {
                let waiting = Arc::clone(service);
                let cancel = self.pending.child_token();
                tokio::spawn(async move {
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(wait) => {
                            waiting.send(SupervisorEvent::WaitElapsed { wait: ticket });
                        }
                    }
                });
            }
            SupervisorAction::WatchSilence { ticket, silent_for } => {
                self.silence.cancel();
                self.silence = CancellationToken::new();
                let watching = Arc::downgrade(service);
                let cancel = self.silence.clone();
                let rest_of_limit = SERVICE_SILENCE_LIMIT.saturating_sub(silent_for);
                tokio::spawn(async move {
                    let watched = tokio::time::Instant::now();
                    tokio::select! {
                        () = cancel.cancelled() => {}
                        () = tokio::time::sleep(rest_of_limit) => {
                            if let Some(watching) = watching.upgrade() {
                                watching.send(SupervisorEvent::SilenceElapsed {
                                    ticket,
                                    at: SystemTime::now(),
                                    silent_for: silent_for + watched.elapsed(),
                                });
                            }
                        }
                    }
                });
            }
            SupervisorAction::ClearSilence => self.silence.cancel(),
            SupervisorAction::CancelPending => {
                self.pending.cancel();
                self.pending = CancellationToken::new();
            }
            SupervisorAction::StopService { launch, end } => {
                self.stop_service(service, launch, end);
            }
            SupervisorAction::CheckJoinedServiceFree { dial } => {
                check_joined_service_free(service, dial);
            }
            SupervisorAction::BeginPlannedRestart => {
                service
                    .dependencies
                    .events
                    .planned_restart_requested(service);
            }
            SupervisorAction::ReportRecovered(cause) => {
                service.dependencies.events.recovered(service, cause);
            }
            SupervisorAction::ReportProcessExited => {
                let exit = self.last_exit.take();
                service
                    .dependencies
                    .events
                    .process_exited(service, exit.as_ref());
            }
            SupervisorAction::ReportSilentEnd { silent_for } => {
                // The stop's own exit, where it came first, gives only the lines printed.
                let exit = silent_exit(self.last_exit.take(), silent_for);
                service
                    .dependencies
                    .events
                    .process_exited(service, Some(&exit));
            }
            SupervisorAction::ReportCrashLoop(start_failure) => {
                clear_home_socket_link(service, service.physical_socket(), self.stop_deadline)
                    .await;
                report_crash_loop(service);
                service
                    .dependencies
                    .events
                    .crash_loop(service, start_failure);
            }
            SupervisorAction::RetireRecord => {
                let retiring = Arc::clone(service);
                tokio::spawn(async move {
                    if let Err(error) = retire_own_record(&retiring).await {
                        CodexTransportDiagnostic::TeardownStepFailed {
                            step: CodexTeardownStep::ServiceStop,
                            error: Box::new(error),
                        }
                        .report();
                    }
                });
            }
            SupervisorAction::ReportStoppedOnFailedStart => {
                service.dependencies.events.start_failed(service);
            }
            // The connection's own drop already reported it, on the reader.
            SupervisorAction::ReportDropped => {}
            SupervisorAction::ReportStartFailed(failure) => {
                CodexTransportDiagnostic::ServiceStartFailed {
                    provider_account_id: service.provider_account_id(),
                    error: Box::new(SharedCodexError(failure)),
                }
                .report();
            }
            SupervisorAction::Publish(availability) => {
                service.publish_availability(availability);
            }
            SupervisorAction::ReportUnanswered => service.publish_unanswered(),
        }
    }

    fn launch(&mut self, service: &Arc<CodexService>, launch: u64) {
        service.routed_dial.store(launch, Ordering::Release);
        let starting = Arc::clone(service);
        let cancel = self.pending.child_token();
        let vacancy = self.vacancy.take();
        let pending = Arc::clone(&self.starting);
        tokio::spawn(async move {
            let held = pending.lock_owned().await;
            let started = start_codex_service(Arc::clone(&starting), launch, cancel, vacancy);
            let input = match started.await {
                Ok(started) => RunnerInput {
                    event: SupervisorEvent::Started {
                        launch,
                        at: Instant::now(),
                        kind: started.kind,
                    },
                    parked: Some((launch, Parked::Started(started, held))),
                    exit: None,
                    vacancy: None,
                    deadline: None,
                },
                Err(failure) => RunnerInput {
                    event: SupervisorEvent::StartFailed {
                        launch,
                        at: SystemTime::now(),
                        failure: Arc::new(failure.error),
                    },
                    parked: Some((
                        launch,
                        Parked::Failed {
                            starting: held,
                            process: failure.process.map(|process| *process),
                            earlier_record_file: failure
                                .earlier_record_file
                                .map(|earlier| *earlier),
                        },
                    )),
                    exit: None,
                    vacancy: None,
                    deadline: None,
                },
            };
            starting.send_input(input);
        });
    }

    fn adopt_start(&mut self, service: &Arc<CodexService>, launch: u64) {
        let Some(Parked::Started(started, _starting)) = self.parked.remove(&launch) else {
            return;
        };
        if let Some(exit) = started
            .process
            .as_ref()
            .and_then(CodexServiceProcess::exited)
        {
            let watching = Arc::downgrade(service);
            tokio::spawn(async move {
                let exit = exit.await;
                if let Some(watching) = watching.upgrade() {
                    watching.send_input(RunnerInput {
                        event: SupervisorEvent::ProcessExited {
                            launch,
                            at: SystemTime::now(),
                        },
                        parked: None,
                        exit: exit.ok(),
                        vacancy: None,
                        deadline: None,
                    });
                }
            });
        }
        log_version(service, &started.version);
        *service.lock_physical_socket() = Some(started.physical_socket);
        if !matches!(&started.process, Some(CodexServiceProcess::Lasting { .. })) {
            service.forget_owned_record();
        }
        *service.lock_live() = super::LiveService {
            connection: Some(started.connection),
            process: started
                .process
                .as_ref()
                .and_then(CodexServiceProcess::process_id)
                .map(|process_id| ProviderProcessIdentity {
                    process_id,
                    spawn_sequence: service.dependencies.processes.mint_spawn_sequence(),
                }),
            version: Some(started.version),
        };
        self.process = started.process;
        if started.is_restart_owed && !service.is_retiring_terminal() {
            service.send(SupervisorEvent::PlannedRestart);
        }
    }

    fn adopt_dial(&mut self, service: &Arc<CodexService>, dial: u64) {
        let Some(Parked::Dialed {
            connection,
            version,
            is_restart_owed,
        }) = self.parked.remove(&dial)
        else {
            return;
        };
        if let Some(version) = &version {
            log_version(service, version);
        }
        let mut live = service.lock_live();
        if version.is_some() {
            live.version = version;
        }
        live.connection = Some(connection);
        drop(live);
        if is_restart_owed && !service.is_retiring_terminal() {
            service.send(SupervisorEvent::PlannedRestart);
        }
    }

    fn tear_down(&mut self, service: &Arc<CodexService>, ticket: u64, end: LastingServiceEnd) {
        let parked = self.parked.remove(&ticket);
        let stopping = Arc::clone(service);
        let deadline = self.stop_deadline;
        tokio::spawn(async move {
            match parked {
                Some(Parked::Started(started, _starting)) => {
                    close_connection(&started.connection, deadline).await;
                    // A canceled join owns no right to stop the previous daemon's terminal.
                    if let Some(process) = started.process
                        && (started.kind != CodexServiceKind::Terminal
                            || process.exited().is_some())
                        && stop_process(&stopping, process, end, deadline).await
                    {
                        clear_home_socket_link(&stopping, Some(started.physical_socket), deadline)
                            .await;
                    }
                    if let Some(earlier_record_file) = started.earlier_record_file {
                        earlier_record_file.restore(&stopping);
                    }
                }
                Some(Parked::Failed {
                    starting: _starting,
                    process,
                    earlier_record_file,
                }) => {
                    if let Some(process) = process {
                        stop_process(&stopping, process, end, deadline).await;
                    }
                    // Only now, so a daemon stop until the process ended left it to this stop.
                    if let Some(earlier_record_file) = earlier_record_file {
                        earlier_record_file.restore(&stopping);
                    }
                }
                Some(Parked::Dialed { connection, .. }) => {
                    close_connection(&connection, deadline).await;
                }
                None => {}
            }
            stopping.send(SupervisorEvent::StopDone { ticket });
        });
    }

    fn disconnect(&mut self, service: &Arc<CodexService>, is_process_gone: bool) {
        let connection = {
            let mut live = service.lock_live();
            if is_process_gone {
                live.process = None;
                live.version = None;
            }
            live.connection.take()
        };
        // The connection's end unloads every conversation on it.
        service.lock_routing().settle_closed(None);
        if is_process_gone {
            self.process = None;
        }
        if let Some(connection) = connection {
            let deadline = self.stop_deadline;
            tokio::spawn(async move { close_connection(&connection, deadline).await });
        }
    }

    fn dial(&self, service: &Arc<CodexService>, dial: u64, attempt: u32) {
        service.routed_dial.store(dial, Ordering::Release);
        let dialing = Arc::clone(service);
        let cancel = self.pending.child_token();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(reconnect_wait(attempt, draw_jitter_sample())) => {}
            }
            // The socket of the service's own process, which the home's link may no longer name.
            let socket = dialing
                .physical_socket()
                .unwrap_or_else(|| dialing.socket_path().to_owned());
            let connected = async {
                let (connection, reply) = connect(
                    &dialing,
                    &socket,
                    dial,
                    CodexSocketWait::Never,
                    None,
                    &cancel,
                )
                .await?;
                let is_restart_owed = if dialing.kind() == CodexServiceKind::Terminal {
                    // A responsive process can refuse the hook read. It is not silent.
                    dialing.send(SupervisorEvent::Answered { dial });
                    !dialing.is_retiring_terminal()
                        && terminal_restart_owed(&dialing, &connection).await?
                } else {
                    false
                };
                Ok::<_, crate::session::errors::CodexError>((connection, reply, is_restart_owed))
            };
            let input = match connected.await {
                Ok((connection, reply, is_restart_owed)) => {
                    let version = match dialing.dependencies.program.resolve(&dialing.home).await {
                        Ok(executable) => read_service_version(&reply, &executable)
                            .inspect_err(|error| report_version_unread(error))
                            .ok(),
                        Err(error) => {
                            report_version_unread(&error);
                            None
                        }
                    };
                    RunnerInput {
                        event: SupervisorEvent::Reconnected {
                            dial,
                            at: Instant::now(),
                        },
                        parked: Some((
                            dial,
                            Parked::Dialed {
                                connection,
                                version,
                                is_restart_owed,
                            },
                        )),
                        exit: None,
                        vacancy: None,
                        deadline: None,
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        error = &error as &(dyn std::error::Error + 'static),
                        attempt,
                        "a Codex service redial failed"
                    );
                    // A socket whose state cannot be read is redialed, never started over.
                    let listening = if let Some(guest) = &dialing.dependencies.guest {
                        let inspect = sidekicks_provider::wsl::inspect_socket(
                            &dialing.dependencies.spawner,
                            guest,
                            &socket,
                            None,
                        );
                        let timeout = dialing.dependencies.startup_timeout;
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => return,
                            read = tokio::time::timeout(timeout, inspect) => read
                                .map_err(io::Error::from)
                                .and_then(|result| result)
                                .map(|(listening, _)| listening),
                        }
                    } else {
                        is_listening(&socket).await
                    };
                    let is_listening = listening.unwrap_or_else(|error| {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "whether the Codex service's socket listens could not be read"
                        );
                        true
                    });
                    RunnerInput::event(SupervisorEvent::ReconnectFailed {
                        dial,
                        is_listening,
                        is_unwaited_process_gone: false,
                    })
                }
            };
            dialing.send_input(input);
        });
    }

    fn stop_service(&mut self, service: &Arc<CodexService>, launch: u64, end: LastingServiceEnd) {
        let connection = std::mem::take(&mut *service.lock_live()).connection;
        service.lock_routing().settle_closed(None);
        let process = self.process.take();
        let stopping = Arc::clone(service);
        let deadline = self.stop_deadline;
        tokio::spawn(async move {
            if let Some(connection) = connection {
                close_connection(&connection, deadline).await;
            }
            if let Some(process) = process
                && stop_process(&stopping, process, end, deadline).await
            {
                clear_home_socket_link(&stopping, stopping.physical_socket(), deadline).await;
            }
            stopping.send(SupervisorEvent::StopDone { ticket: launch });
        });
    }
}

// A personal service can vacate its socket while this connection is still open. A listing
// alone never authorizes stopping the listener. Take a genuine vacancy under Codex's lock.
fn check_joined_service_free(service: &Arc<CodexService>, dial: u64) {
    // A joined distribution service belongs to its user. It must never run a host stop command.
    if service.dependencies.guest.is_some() {
        return;
    }
    let Ok(connection) = service.connection() else {
        return;
    };
    let checking = Arc::clone(service);
    service.dependencies.tasks.spawn(async move {
        match read_codex_loaded_threads(&connection).await {
            Ok(loaded) if loaded.is_empty() => {}
            Ok(_still_used) => return,
            Err(error) => {
                tracing::debug!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "whether Codex's own service is free could not be read"
                );
                return;
            }
        }
        match TerminalVacancy::observe(&checking).await {
            Ok(Some(lock)) => checking.send_input(RunnerInput {
                event: SupervisorEvent::JoinedServiceFreed { dial },
                parked: None,
                exit: None,
                vacancy: Some(lock),
                deadline: None,
            }),
            Ok(None) => {}
            Err(error) => tracing::debug!(
                error = &error as &(dyn std::error::Error + 'static),
                "the terminal socket could not be checked"
            ),
        }
    });
}

// The end of a service the daemon stopped after `silent_for` of silence, with the lines the stop's
// exit read.
fn silent_exit(stopped: Option<ProcessExit>, silent_for: Duration) -> ProcessExit {
    let output_tail = match stopped {
        Some(ProcessExit::Code(ended)) => ended.output_tail,
        Some(ProcessExit::Signal(ended)) => ended.output_tail,
        Some(ProcessExit::Silent(ended)) => ended.output_tail,
        None => FreeFormText::new(OutputTail::<PROVIDER_FAILURE_DETAIL_MAX_LEN>::new().into_text())
            .expect("an empty tail reads as a short, non-blank phrase"),
    };
    ProcessExit::Silent(ProcessExitAfterSilence {
        silent_seconds: SafeInt::new(silent_for.as_secs())
            .expect("a watch runs out at its limit or later, far below 2^53 seconds"),
        exit_code: None,
        signal: None,
        output_tail,
    })
}

fn report_crash_loop(service: &CodexService) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: service.provider_account_id(),
        kind: DriverDiagnosticKind::ProviderCrashLoop,
        raw_wire_type: None,
        disposition_reason: "the Codex service ended on its own too many times in the crash \
                             window, so it was not restarted"
            .to_owned(),
        details: serde_json::Map::new(),
    });
}

// Logs the version a connect read, never branching on it.
fn log_version(service: &CodexService, version: &SpawnedProviderVersionReading) {
    tracing::info!(
        provider_account_id = service
            .provider_account_id()
            .as_ref()
            .map(ProviderAccountId::as_str),
        version = version.report.raw_version.as_str(),
        executable = %version.resolved_executable_path.display(),
        "the Codex service reported its version"
    );
}

fn report_version_unread(error: &(dyn std::error::Error + 'static)) {
    tracing::warn!(
        error,
        "the version of a redialed Codex service could not be read"
    );
}

// Closes `connection`, by `deadline` where the daemon's stop gives one; it is marked closed first.
async fn close_connection(
    connection: &CodexAppServerConnection,
    deadline: Option<tokio::time::Instant>,
) {
    match run_until(deadline, connection.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(
            error = &error as &(dyn std::error::Error + 'static),
            "a Codex connection did not close cleanly"
        ),
        Err(cut) => tracing::debug!(
            error = &cut as &(dyn std::error::Error + 'static),
            "a Codex connection's close was cut at the daemon's stop deadline"
        ),
    }
}

// Ends a service process by its kind: the daemon's own child asked to stop and killed once the
// grace runs out; a lasting service as `end` says: drained to its end, stopped with its record
// removed, or left running in its record. Under the daemon's stop every step ends by `deadline`,
// each kill a reap share before it: a child's exit not read by then is left to its owner, a drain
// cut while begun is left draining in its record, and a stop cut keeps its record for the next
// start to retire. Answers whether it was ended, `false` for a lasting service the deadline cut.
async fn stop_process(
    service: &CodexService,
    process: CodexServiceProcess,
    end: LastingServiceEnd,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    match process {
        CodexServiceProcess::Managed(managed) => {
            let kill_at = deadline.map_or_else(
                || tokio::time::Instant::now() + SERVICE_STOP_GRACE,
                |deadline| deadline - KILL_REAP_SHARE,
            );
            if managed.stop_until(kill_at).await.is_none() {
                match run_until(deadline, managed.exited()).await {
                    Ok(Ok(_killed)) => {}
                    Ok(Err(error)) => {
                        report_stop_failed(io::Error::new(error.kind(), error.to_string()));
                    }
                    Err(cut) => tracing::warn!(
                        error = &cut as &(dyn std::error::Error + 'static),
                        process_id = managed.process_id(),
                        "a Codex service killed before the daemon's stop deadline is left to its \
                         owner"
                    ),
                }
            }
        }
        CodexServiceProcess::Lasting {
            service: lasting,
            record_file,
        } => match end {
            LastingServiceEnd::Keep => return false,
            LastingServiceEnd::Drain => {
                return drain_lasting_service(
                    &service.dependencies.drains,
                    lasting,
                    record_file,
                    deadline,
                )
                .await;
            }
            LastingServiceEnd::Stop => {
                let stop = async {
                    let locked = tokio::task::spawn_blocking(move || record_file.lock()).await??;
                    let locked = Arc::new(locked);
                    let grace = deadline.map_or(SERVICE_STOP_GRACE, stop_grace_by);
                    lasting.stop(grace, &locked).await?;
                    let stopped = lasting.record().clone();
                    tokio::task::spawn_blocking(move || locked.remove_if_naming(&stopped)).await?
                };
                if let Err(error) = run_until(deadline, stop)
                    .await
                    .unwrap_or_else(|cut| Err(io::Error::new(io::ErrorKind::TimedOut, cut)))
                {
                    report_stop_failed(error);
                    return false;
                }
            }
        },
    }
    true
}

// Takes the home's link off `physical_socket`, where the socket of the service's ended process
// really was: a clean exit removed Codex's own link already, a killed one left it dangling, and a
// link the daemon moved onto another service's socket is left.
async fn clear_home_socket_link(
    service: &CodexService,
    physical_socket: Option<PathBuf>,
    deadline: Option<tokio::time::Instant>,
) {
    // Joined services own their own links. The distribution checks its own link under its lock.
    if service.dependencies.guest.is_some() || service.process_record_file().is_none() {
        return;
    }
    let Some(physical_socket) = physical_socket else {
        return;
    };
    let now = tokio::time::Instant::now();
    let end = deadline.unwrap_or_else(|| now + service.dependencies.startup_timeout);
    if end <= now {
        return;
    }
    let clear = clear_ended_socket_link(&service.socket.home_socket, &physical_socket);
    if let Err(error) = tokio::time::timeout_at(end, clear)
        .await
        .map_err(io::Error::from)
        .and_then(|cleared| cleared)
    {
        report_stop_failed(error);
    }
}

/// Reports a failed step of a service's stop, which the stop carries on past.
pub(super) fn report_stop_failed(error: io::Error) {
    CodexTransportDiagnostic::TeardownStepFailed {
        step: CodexTeardownStep::ServiceStop,
        error: Box::new(error),
    }
    .report();
}
