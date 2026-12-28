//! The task that moves one service's state: it reads one event at a time, hands it to the
//! transition table and carries out every action the table answers before it reads the next.
//! What an action starts runs in a task of its own and reports back as an event under its ticket,
//! parking any connection or process it made for the runner to adopt or tear down.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use sidekicks_contracts::daemon::lifecycle::DAEMON_STOP_TERMINAL_DRAIN_MS;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::control::{ProcessExit, ProcessExitAfterSilence};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::ports::StartAccount;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;
use sidekicks_std::output_tail::OutputTail;
use tokio::sync::{OwnedMutexGuard, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::own_record::{EarlierRecordFile, retire_own_record};
use crate::service::supervisor::rate_limit_readings::QuotaThreads;
use crate::service::supervisor::refusals::SharedCodexError;
use crate::service::supervisor::start::{
    CodexServiceProcess, StartedService, TerminalVacancy, read_codex_loaded_threads,
    start_codex_service,
};
use crate::service::supervisor::transition::action::SupervisorAction;
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::service::supervisor::transition::state::SupervisorState;
use crate::service::supervisor::transition::{CodexServiceAvailability, SERVICE_SILENCE_LIMIT};
use crate::service::threads::CodexServiceThreads;
use crate::service::trust::TerminalVerification;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::{CodexTeardownStep, CodexTransportDiagnostic};

mod dial;
mod stop;

pub(super) use stop::{PendingStop, report_stop_failed};
use stop::{StopReceipt, StopResult, clear_home_socket_link, close_connection};

/// How long the daemon's own service has to stop before it is killed, as long as the daemon
/// gives every child at its own stop.
pub(in crate::service) const SERVICE_STOP_GRACE: Duration =
    Duration::from_millis(DAEMON_STOP_TERMINAL_DRAIN_MS);

/// What a stop held to the daemon's stop deadline keeps back from its grace, so a service killed
/// at the grace's end is reaped and its record removed before the deadline cuts the stop.
const KILL_REAP_SHARE: Duration = Duration::from_millis(500);

/// One event for the runner, with what its outcome parked for the runner to adopt or tear down.
pub(super) struct RunnerInput {
    /// A reservation belongs only to the launch this event requests.
    pub(super) start_account: Option<StartAccount>,
    event: SupervisorEvent,
    // A decision made about a running service never acts on a later launch.
    expected_launch: Option<u64>,
    // A stop must observe all earlier inputs, including a still queued Start.
    stop_receipt: Option<StopReceipt>,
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
    Started(StartedService, OwnedMutexGuard<Option<PendingStop>>),
    Failed {
        starting: OwnedMutexGuard<Option<PendingStop>>,
        process: Option<CodexServiceProcess>,
        // The name to put back once `process` is stopped.
        earlier_record_file: Option<EarlierRecordFile>,
    },
    Dialed {
        connection: Arc<CodexAppServerConnection>,
        version: Option<SpawnedProviderVersionReading>,
        terminal: TerminalVerification,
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
    // A launch remains here until adopted or torn down. A stop on an adopted service
    // also keeps its ticket here until cleanup completes, independent of later starts.
    unsettled: HashMap<u64, watch::Sender<Option<StopResult>>>,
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
    stop_deadline: watch::Sender<Option<tokio::time::Instant>>,
}

impl RunnerInput {
    /// An event that parks nothing.
    pub(super) fn event(event: SupervisorEvent) -> Self {
        Self {
            event,
            start_account: None,
            parked: None,
            exit: None,
            vacancy: None,
            deadline: None,
            expected_launch: None,
            stop_receipt: None,
        }
    }

    /// Applies this input only to the launch on which the caller decided.
    pub(super) fn for_launch(mut self, launch: u64) -> Self {
        self.expected_launch = Some(launch);
        self
    }
}

/// The grace of a service's stop that must end by the daemon's stop `deadline`: what is left of it
/// less the kill's reap share.
pub(super) fn stop_grace_by(deadline: tokio::time::Instant) -> Duration {
    deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .saturating_sub(KILL_REAP_SHARE)
}

impl CodexService {
    /// Bind before writing on this exact connection, under the lock that withdraws it.
    /// A socket redial keeps the same recipient, even for a listener with no known pid.
    pub(crate) fn bind_approval(
        &self,
        connection: &Arc<CodexAppServerConnection>,
        bind: &dyn Fn(u64),
    ) -> bool {
        let mut live = self.lock_live();
        if !live
            .connection
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, connection))
        {
            return false;
        }
        let process = live.process;
        let sequence = live.approval_sequence.get_or_insert_with(|| {
            process.map_or_else(
                || self.dependencies.processes.mint_spawn_sequence(),
                |identity| identity.spawn_sequence,
            )
        });
        bind(*sequence);
        true
    }

    // Releasing a process must also cover agents or conversations already detached from it.
    fn release_approvals(&self, sequence: Option<u64>) {
        if let (Some(sequence), Some(port)) = (sequence, self.dependencies.reviewer_denials.port())
        {
            port.release_held_presses(sequence);
        }
    }

    /// A confirmed process exit withdraws the connection and settles its presses together.
    pub(crate) fn withdraw_exited_process(&self) -> Option<Arc<CodexAppServerConnection>> {
        let mut live = self.lock_live();
        let connection = live.withdraw_connection(true);
        let sequence = live.approval_sequence.take();
        drop(live);
        self.release_approvals(sequence);
        connection
    }
}

impl super::LiveService {
    // Invalidate outstanding hooks under the same lock that withdraws the
    // connection. The closing handshake can finish much later.
    fn withdraw_connection(
        &mut self,
        forget_process: bool,
    ) -> Option<Arc<CodexAppServerConnection>> {
        if let Some(connection) = &self.connection {
            connection.revoke_hooks();
        }
        if forget_process {
            self.retained = false;
            self.process = None;
            self.version = None;
            self.target = None;
            self.credential = None;
        }
        self.hook_commands = None;
        self.terminal_messages = None;
        self.connection.take()
    }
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
            unsettled: HashMap::new(),
            process: None,
            pending: CancellationToken::new(),
            silence: CancellationToken::new(),
            last_exit: None,
            vacancy: None,
            stop_deadline: watch::channel(None).0,
        }
    }

    /// Runs until the service is let go of: each event in turn, and between them the report of
    /// the held frames that fell due, re-armed whenever the oldest held frame changes.
    pub(super) async fn run(mut self) {
        let mut login = self
            .service
            .upgrade()
            .filter(|service| service.kind() == CodexServiceKind::Account)
            .and_then(|service| service.dependencies.personal_home.login());
        loop {
            let held_frame_due = *self.held_frame_expiry.borrow_and_update();
            let input = tokio::select! {
                input = self.inputs.recv() => input,
                changed = async {
                    match &mut login {
                        Some(login) => login.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if !changed {
                        login = None;
                    } else if let Some(service) = self.service.upgrade() {
                        service.request_home_change(false);
                    }
                    continue;
                }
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
                start_account,
                parked,
                exit,
                vacancy,
                deadline,
                expected_launch,
                stop_receipt,
            } = input;
            // A selected start may join an existing launch. Never turn a stop into
            // a deferred restart that would lose this caller's account reservation.
            if start_account.is_some()
                && matches!(
                    service.lock_supervision().state(),
                    SupervisorState::Stopping { .. }
                )
            {
                continue;
            }
            if matches!(event, SupervisorEvent::PersonalHomeChanged { .. })
                && !service.personal_home_changed()
            {
                continue;
            }
            if let Some(launch) = expected_launch
                && service.current_launch() != Some(launch)
            {
                if let Some(receipt) = stop_receipt {
                    self.acknowledge_old_stop(launch, receipt);
                }
                continue;
            }
            if let Some((ticket, parked)) = parked {
                if let Parked::Dialed { connection, .. } = &parked
                    && connection.is_closed()
                {
                    // Dropped may have been handled while still reconnecting.
                    event = SupervisorEvent::ReconnectFailed {
                        dial: ticket,
                        is_listening: true,
                        is_unwaited_process_gone: false,
                    };
                } else {
                    self.parked.insert(ticket, parked);
                }
            }
            if let SupervisorEvent::ProcessExited { launch, .. } = &event
                && matches!(
                    service.lock_supervision().state(),
                    SupervisorState::Up { launch: ticket, .. }
                        | SupervisorState::Reconnecting { launch: ticket, .. }
                        | SupervisorState::Stopping { launch: ticket, .. }
                        if ticket == launch
                )
            {
                self.last_exit = exit;
            }
            self.vacancy = vacancy;
            if let Some(deadline) = deadline {
                self.stop_deadline.send_if_modified(|held| {
                    if held.is_some() {
                        return false;
                    }
                    *held = Some(deadline);
                    true
                });
            }
            self.read_process_gone(&service, &mut event).await;
            let completed = if let SupervisorEvent::StopDone { ticket, result } = &event {
                Some((*ticket, result.clone()))
            } else if let SupervisorEvent::ReconnectFailed { dial, .. } = &event {
                Some((*dial, Ok(())))
            } else {
                None
            };
            let actions = service.lock_supervision().transition(event);
            for action in actions {
                self.carry_out(&service, action, start_account.as_ref())
                    .await;
            }
            // A lock no start took is let go of with its event.
            self.vacancy = None;
            if let Some((ticket, result)) = completed {
                self.finish(ticket, result);
            }
            if let Some(receipt) = stop_receipt {
                self.acknowledge_stop(&service, receipt);
            }
        }
    }

    // A lasting service a former daemon started has no exit to wait on, so a drop or a failed
    // redial reads whether its pinned process is gone.
    async fn read_process_gone(&mut self, owner: &CodexService, event: &mut SupervisorEvent) {
        let (SupervisorEvent::Dropped {
            dial,
            is_unwaited_process_gone,
            ..
        }
        | SupervisorEvent::ReconnectFailed {
            dial,
            is_unwaited_process_gone,
            ..
        }) = event
        else {
            return;
        };
        if !owner.is_routed_dial(*dial) {
            return;
        }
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

    async fn carry_out(
        &mut self,
        service: &Arc<CodexService>,
        action: SupervisorAction,
        account: Option<&StartAccount>,
    ) {
        match action {
            SupervisorAction::Launch { launch } => self.launch(service, launch, account.cloned()),
            SupervisorAction::AdoptStart { launch } => self.adopt_start(service, launch),
            SupervisorAction::AdoptDial { dial } => self.adopt_dial(service, dial),
            SupervisorAction::TearDown { ticket, end } => self.tear_down(service, ticket, end),
            SupervisorAction::Disconnect { is_process_gone } => {
                self.disconnect(service, is_process_gone).await;
                if is_process_gone && self.vacancy.is_none() {
                    clear_home_socket_link(service, service.physical_socket(), self.deadline())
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
                clear_home_socket_link(service, service.physical_socket(), self.deadline()).await;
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
                // A capture during the start or reconnect can precede adoption.
                if matches!(availability, CodexServiceAvailability::Up)
                    && service.personal_home_changed()
                {
                    service.request_home_change(false);
                }
                service.publish_availability(availability);
            }
            SupervisorAction::ReportUnanswered => service.publish_unanswered(),
        }
    }

    fn launch(&mut self, service: &Arc<CodexService>, launch: u64, account: Option<StartAccount>) {
        self.track(launch);
        self.last_exit = None;
        service.routed_dial.store(launch, Ordering::Release);
        let starting = Arc::clone(service);
        let cancel = self.pending.child_token();
        let vacancy = self.vacancy.take();
        let pending = Arc::clone(&service.starting);
        let deadline = self.stop_deadline.subscribe();
        tokio::spawn(async move {
            let mut held = pending.lock_owned().await;
            let started = match PendingStop::retry(&mut held, &starting, deadline).await {
                Ok(()) => {
                    start_codex_service(
                        Arc::clone(&starting),
                        launch,
                        cancel,
                        vacancy,
                        account.as_ref().map(|held| &held.account),
                    )
                    .await
                }
                Err(error) => Err(error.into()),
            };
            let input = match started {
                Ok(started) => RunnerInput {
                    start_account: None,
                    event: SupervisorEvent::Started {
                        launch,
                        at: Instant::now(),
                        kind: started.kind,
                    },
                    parked: Some((launch, Parked::Started(started, held))),
                    exit: None,
                    vacancy: None,
                    deadline: None,
                    expected_launch: None,
                    stop_receipt: None,
                },
                Err(failure) => RunnerInput {
                    start_account: None,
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
                    expected_launch: None,
                    stop_receipt: None,
                },
            };
            starting.send_input(input);
        });
    }

    fn adopt_start(&mut self, service: &Arc<CodexService>, launch: u64) {
        self.finish(launch, Ok(()));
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
                let result = exit.await;
                let Some(watching) = watching.upgrade() else {
                    return;
                };
                let input = match result {
                    Ok(exit) => {
                        let mut input = RunnerInput::event(SupervisorEvent::ProcessExited {
                            launch,
                            at: SystemTime::now(),
                        });
                        input.exit = Some(exit);
                        input
                    }
                    Err(error) => {
                        // Keep the original process in the stop path. A failed wait
                        // must never disconnect a later launch or release its home.
                        tracing::warn!(
                            error = error.as_ref() as &(dyn std::error::Error + 'static),
                            "the Codex exit could not be confirmed, stopping that launch"
                        );
                        RunnerInput::event(SupervisorEvent::Stop).for_launch(launch)
                    }
                };
                watching.send_input(input);
            });
        }
        log_version(service, &started.version);
        *service.lock_physical_socket() = Some(started.physical_socket);
        if !matches!(&started.process, Some(CodexServiceProcess::Lasting { .. })) {
            service.forget_owned_record();
        }
        let retained = started
            .earlier_record_file
            .as_ref()
            .is_some_and(|prior| prior.is_joining());
        // A planned stop can leave the process running. Only adopting a
        // newly started process proves all of its predecessor's caches are gone.
        if started.process.is_some() && !retained {
            service.lock_routing().rate_limits.threads = QuotaThreads::default();
        }
        if started.earlier_record_file.is_none() || retained {
            // A rejoined process has only its record. A transient child uses
            // pipes. Neither writes through a previous launch's log handle.
            *service.lock_lasting_log_file() = None;
        }
        // A new launch cannot establish that an earlier listener exited. Leave
        // unanswered presses with their original process. Redials use adopt_dial.
        *service.lock_live() = super::LiveService {
            approval_sequence: None,
            retained,
            connection: Some(started.connection),
            hook_commands: started.terminal.commands,
            terminal_messages: None,
            process: started
                .process
                .as_ref()
                .and_then(CodexServiceProcess::process_id)
                .map(|process_id| ProviderProcessIdentity {
                    process_id,
                    spawn_sequence: service.dependencies.processes.mint_spawn_sequence(),
                }),
            version: Some(started.version),
            target: started.target,
            credential: started.credential,
        };
        self.process = started.process;
        if retained {
            service.check_quota_threads(launch, None);
        }
        if (started.terminal.restart || started.telemetry_moved) && !service.is_retiring_terminal()
        {
            service.request_planned_restart();
        }
    }

    fn adopt_dial(&mut self, service: &Arc<CodexService>, dial: u64) {
        self.finish(dial, Ok(()));
        let Some(Parked::Dialed {
            connection,
            version,
            terminal,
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
        live.terminal_messages = None;
        live.connection = Some(connection);
        live.hook_commands = terminal.commands;
        drop(live);
        service.check_quota_threads(dial, None);
        if terminal.restart && !service.is_retiring_terminal() {
            service.request_planned_restart();
        }
    }

    async fn disconnect(&mut self, service: &Arc<CodexService>, is_process_gone: bool) {
        // A joined listener can vacate its socket while still running. Only
        // an observed exit or the end of a pinned process releases approvals.
        let connection = if is_process_gone && self.process.is_some() {
            service.withdraw_exited_process()
        } else {
            service.lock_live().withdraw_connection(is_process_gone)
        };
        if is_process_gone {
            service.retire_personal_files();
            {
                let mut routing = service.lock_routing();
                routing.settle_closed(None);
                routing.rate_limits.threads = QuotaThreads::default();
            }
            service.release_record_stop();
            self.process = None;
        } else {
            service.lock_routing().release_waiters(None);
        }
        if let Some(connection) = connection {
            close_connection(&connection, self.deadline()).await;
        }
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
        match read_codex_loaded_threads(&connection, Some(&checking)).await {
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
                start_account: None,
                event: SupervisorEvent::JoinedServiceFreed { dial },
                parked: None,
                exit: None,
                vacancy: Some(lock),
                deadline: None,
                expected_launch: None,
                stop_receipt: None,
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
        version = version.report.parsed_version.as_deref(),
        executable = %version.resolved_executable_path.display(),
        "the Codex service reported its version"
    );
}
