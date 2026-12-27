//! Stop receipts cover the tickets accepted before the request. A later start
//! cannot hide the end of an earlier launch or reacquire an unconfirmed process.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, run_until};
use sidekicks_provider::wsl::hang_up_child;
use tokio::sync::{OwnedMutexGuard, oneshot, watch};
use tokio::time::{Instant, timeout_at};

use super::{
    KILL_REAP_SHARE, Parked, RunnerInput, SERVICE_STOP_GRACE, ServiceRunner, stop_grace_by,
};
use crate::service::home::CodexHomeKind;
use crate::service::process::{
    CodexListener, LaunchFolders, ManagedCodexService, UnconfirmedLaunch,
};
use crate::service::socket_link::clear_ended_socket_link;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::drain::drain_lasting_service;
use crate::service::supervisor::own_record::EarlierRecordFile;
use crate::service::supervisor::refusals::SharedCodexError;
use crate::service::supervisor::start::CodexServiceProcess;
use crate::service::supervisor::transition::action::LastingServiceEnd;
use crate::service::supervisor::transition::event::SupervisorEvent;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;
use crate::transport::diagnostics::{CodexTeardownStep, CodexTransportDiagnostic};

/// The teardown outcome shared by every waiter on a ticket.
pub(super) type StopResult = Result<(), Arc<CodexError>>;

type Ticket = watch::Receiver<Option<StopResult>>;

/// The set of outstanding tickets when the runner accepted the stop.
pub(super) type StopReceipt = oneshot::Sender<Vec<Ticket>>;

/// An explicit stop that must finish before the service can start again. Keep
/// the pin, the record and the authority to restore the previous publication.
pub(in crate::service::supervisor) struct PendingStop {
    approval_sequence: Option<u64>,
    ticket: u64,
    process: CodexServiceProcess,
    drain: bool,
    physical_socket: Option<PathBuf>,
    earlier: Option<EarlierRecordFile>,
}

type StopDeadline = watch::Receiver<Option<Instant>>;

struct Stop {
    approval_sequence: Option<u64>,
    ticket: u64,
    process: Option<CodexServiceProcess>,
    earlier: Option<EarlierRecordFile>,
    physical_socket: Option<PathBuf>,
    end: LastingServiceEnd,
}

impl CodexService {
    /// Stops this launch. A joined service is only disconnected. Fails if a
    /// process cannot be confirmed stopped or the runner could not answer.
    pub(crate) async fn stop(&self) -> Result<(), CodexError> {
        RunnerInput::event(SupervisorEvent::Stop)
            .stop_and_wait(self)
            .await
    }

    /// Fails closed on a service that lost track of its payer. A later launch
    /// cannot inherit this stop. Fails as [`Self::stop`] does.
    pub(in crate::service::supervisor) async fn stop_launch(
        &self,
        launch: u64,
    ) -> Result<(), CodexError> {
        RunnerInput::event(SupervisorEvent::Stop)
            .for_launch(launch)
            .stop_and_wait(self)
            .await
    }

    /// Closes this supervisor permanently, even to holders that kept a handle
    /// before withdrawal. Fails as [`Self::stop`] does.
    pub(in crate::service) async fn retire(&self) -> Result<(), CodexError> {
        RunnerInput::event(SupervisorEvent::Shutdown {
            intent: DaemonStopIntent::Stop,
        })
        .stop_and_wait(self)
        .await
    }

    /// Shuts down for good with the daemon. A restart leaves a lasting service
    /// running in its record. The same deadline bounds stops already under way.
    /// Report and return any failed or unconfirmed stop.
    pub(crate) async fn shutdown(
        &self,
        intent: DaemonStopIntent,
        deadline: Instant,
    ) -> Result<(), CodexError> {
        let mut input = RunnerInput::event(SupervisorEvent::Shutdown { intent });
        input.deadline = Some(deadline);
        let result = timeout_at(deadline, input.stop_and_wait(self)).await;
        match &result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(
                error = error as &(dyn std::error::Error + 'static),
                "the Codex service did not finish shutting down"
            ),
            Err(cut) => tracing::debug!(
                error = cut as &(dyn std::error::Error + 'static),
                "a Codex service's shutdown was cut at the daemon's stop deadline"
            ),
        }
        result.map_err(stop_error)?
    }
}

impl RunnerInput {
    async fn stop_and_wait(mut self, service: &CodexService) -> Result<(), CodexError> {
        let (send, accepted) = oneshot::channel();
        self.stop_receipt = Some(send);
        let permanent = matches!(self.event, SupervisorEvent::Shutdown { .. });
        service.send_input(self);
        let settle = async {
            let tickets = accepted.await.map_err(stop_error)?;
            let result = wait_for_tickets(tickets).await;
            if permanent {
                service.retire_released_record().await?;
            }
            result
        };
        if !permanent {
            return settle.await;
        }
        // Close hook admission independently of the runner. A failed service stop
        // must still give the private read a chance to settle its original child.
        let (stopped, hooks) = tokio::join!(
            settle,
            service
                .hook_identities
                .retire(service.dependencies().startup_timeout)
        );
        stopped.and(hooks)
    }
}

async fn wait_for_tickets(tickets: Vec<Ticket>) -> Result<(), CodexError> {
    let mut first = None;
    for mut ticket in tickets {
        match ticket.wait_for(Option::is_some).await {
            Ok(result) => {
                if let Some(Err(error)) = result.as_ref() {
                    first.get_or_insert_with(|| stop_error(SharedCodexError(Arc::clone(error))));
                }
            }
            Err(error) => {
                first.get_or_insert_with(|| stop_error(error));
            }
        }
    }
    first.map_or(Ok(()), Err)
}

fn stop_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> CodexError {
    CodexError::Transport {
        detail: "The Codex service could not be stopped.".to_owned(),
        cause: Some(error.into()),
    }
}

impl ServiceRunner {
    /// The deadline shared by all work during daemon shutdown.
    pub(super) fn deadline(&self) -> Option<Instant> {
        *self.stop_deadline.borrow()
    }

    /// Opens the receipt for a launch, redial or stop.
    pub(super) fn track(&mut self, ticket: u64) {
        self.unsettled.insert(ticket, watch::channel(None).0);
    }

    /// Completes this ticket for all waiters, independently of any later start.
    pub(super) fn finish(&mut self, ticket: u64, result: StopResult) {
        if let Some(done) = self.unsettled.remove(&ticket) {
            done.send_replace(Some(result));
        }
    }

    /// Takes the ordered snapshot only after applying the stop to the supervisor.
    pub(super) fn acknowledge_stop(&mut self, service: &Arc<CodexService>, receipt: StopReceipt) {
        // Exclude the log expiry check so only a real start or stop can
        // prevent this receipt from taking an outstanding teardown.
        let starting = {
            let _supervision = service.lock_supervision();
            Arc::clone(&service.starting).try_lock_owned()
        };
        // A known failure can be retried by a later stop, even after supervisor
        // shutdown. Do not claim a new start or replace another pending receipt.
        if let Ok(mut held) = starting
            && let Some(prior) = held.as_ref()
            && !self.unsettled.contains_key(&prior.ticket)
        {
            let ticket = prior.ticket;
            self.track(ticket);
            let stopping = Arc::clone(service);
            let deadline = self.stop_deadline.subscribe();
            tokio::spawn(async move {
                let result = PendingStop::retry(&mut held, &stopping, deadline).await;
                drop(held);
                complete(&stopping, ticket, result);
            });
        }
        let _sent = receipt.send(self.tickets());
    }

    /// A stop scoped to an earlier launch can only join its own remaining teardown.
    pub(super) fn acknowledge_old_stop(&self, launch: u64, receipt: StopReceipt) {
        let pending = self.unsettled.get(&launch).map(watch::Sender::subscribe);
        let _sent = receipt.send(pending.into_iter().collect());
    }

    fn tickets(&self) -> Vec<Ticket> {
        self.unsettled
            .values()
            .map(watch::Sender::subscribe)
            .collect()
    }

    /// Releases the result of a stale or failed start or redial.
    pub(super) fn tear_down(
        &mut self,
        service: &Arc<CodexService>,
        ticket: u64,
        end: LastingServiceEnd,
    ) {
        let parked = self.parked.remove(&ticket);
        let stopping = Arc::clone(service);
        let deadline = self.stop_deadline.subscribe();
        tokio::spawn(async move {
            let result = match parked {
                Some(Parked::Started(started, held)) => {
                    let limit = *deadline.borrow();
                    close_connection(&started.connection, limit).await;
                    let stop = Stop {
                        approval_sequence: None,
                        ticket,
                        process: started.process,
                        physical_socket: Some(started.physical_socket),
                        earlier: started.earlier_record_file.map(|prior| *prior),
                        end,
                    };
                    stop.run(held, &stopping, deadline).await
                }
                Some(Parked::Failed {
                    starting,
                    process,
                    earlier_record_file,
                }) => {
                    let stop = Stop {
                        approval_sequence: None,
                        ticket,
                        process,
                        physical_socket: None,
                        earlier: earlier_record_file,
                        end,
                    };
                    stop.run(starting, &stopping, deadline).await
                }
                Some(Parked::Dialed { connection, .. }) => {
                    let limit = *deadline.borrow();
                    close_connection(&connection, limit).await;
                    Ok(())
                }
                None => Ok(()),
            };
            complete(&stopping, ticket, result);
        });
    }

    /// Takes the live process and connection out of service under this launch.
    pub(super) fn stop_service(
        &mut self,
        service: &Arc<CodexService>,
        launch: u64,
        end: LastingServiceEnd,
    ) {
        let dialing = self.tickets();
        self.track(launch);
        let (connection, approval_sequence) = {
            let mut live = service.lock_live();
            let connection = live.withdraw_connection(true);
            // Joined and retained processes can still take the request after a disconnect.
            let sequence = match (&self.process, end) {
                (None, _)
                | (Some(CodexServiceProcess::Lasting { .. }), LastingServiceEnd::Keep) => None,
                _ => live.approval_sequence.take(),
            };
            (connection, sequence)
        };
        service.lock_routing().settle_closed(None);
        let stop = Stop {
            approval_sequence,
            ticket: launch,
            process: self.process.take(),
            physical_socket: service.physical_socket(),
            earlier: None,
            end,
        };
        let starting = Arc::clone(&service.starting);
        let stopping = Arc::clone(service);
        let deadline = self.stop_deadline.subscribe();
        tokio::spawn(async move {
            if let Some(connection) = connection {
                let limit = *deadline.borrow();
                close_connection(&connection, limit).await;
            }
            let held = starting.lock_owned().await;
            let result = stop.run(held, &stopping, deadline).await;
            // CancelPending stood down the dial. It can still be delivering a
            // successful connection, which the runner must close before restart.
            let dialed = wait_for_tickets(dialing).await;
            complete(&stopping, launch, result.and(dialed));
        });
    }
}

fn complete(service: &CodexService, ticket: u64, result: Result<(), CodexError>) {
    if let Err(error) = &result {
        tracing::warn!(
            error = error as &(dyn std::error::Error + 'static),
            "the Codex service stop could not be confirmed"
        );
    }
    service.send(SupervisorEvent::StopDone {
        ticket,
        result: result.map_err(Arc::new),
    });
}

impl Stop {
    async fn run(
        self,
        mut held: OwnedMutexGuard<Option<PendingStop>>,
        service: &CodexService,
        deadline: StopDeadline,
    ) -> Result<(), CodexError> {
        if let Some(prior) = self.earlier.as_ref().filter(|prior| prior.is_joining()) {
            // A failed join leaves the service available for rejoin or daemon stop.
            prior.restore(service);
            return Ok(());
        }
        match (self.process, self.end) {
            (None, _) => PendingStop::retry(&mut held, service, deadline).await?,
            (
                Some(CodexServiceProcess::Lasting {
                    unpublished: None, ..
                }),
                LastingServiceEnd::Keep,
            ) => {}
            (Some(process), end) => {
                // A failed first publication cannot leave an orphan, even on Restart.
                let drain = end == LastingServiceEnd::Drain
                    && match &process {
                        CodexServiceProcess::Lasting { unpublished, .. } => unpublished.is_none(),
                        CodexServiceProcess::Unconfirmed(_) => false,
                        CodexServiceProcess::Managed(_) => {
                            // A guest terminal starts accepting clients on the fixed
                            // socket as soon as it confirms its own launch.
                            service.home.kind == CodexHomeKind::PersonalFolder
                                && service.dependencies.guest.is_some()
                                && self.physical_socket.is_some()
                        }
                    };
                *held = Some(PendingStop {
                    approval_sequence: self.approval_sequence,
                    ticket: self.ticket,
                    process,
                    drain,
                    physical_socket: self.physical_socket,
                    earlier: self.earlier,
                });
                return PendingStop::retry(&mut held, service, deadline).await;
            }
        }
        if let Some(prior) = self.earlier {
            prior.restore(service);
        }
        Ok(())
    }
}

impl PendingStop {
    /// Keeps the same pin until termination is established. Fails on a stop,
    /// reap or record error, or when shutdown reaches its deadline.
    pub(super) async fn retry(
        held: &mut Option<Self>,
        service: &CodexService,
        deadline: StopDeadline,
    ) -> Result<(), CodexError> {
        let Some(prior) = held.as_ref() else {
            return Ok(());
        };
        match &prior.process {
            CodexServiceProcess::Unconfirmed(pending) => {
                settle_launch(pending, deadline.clone()).await?;
            }
            CodexServiceProcess::Managed(managed) => {
                if let Err(error) =
                    stop_managed(service, managed, prior.drain, deadline.clone()).await
                {
                    // An exit reply can be lost after a successful guest launch. Only
                    // its own private directory can independently confirm that reap.
                    let Some(folder) = service
                        .launch_folders
                        .get()
                        .and_then(LaunchFolders::private_read)
                    else {
                        return Err(error);
                    };
                    if !matches!(managed.listener(), CodexListener::Guest(_))
                        || !matches!(managed.exited().peek(), Some(Err(_)))
                    {
                        return Err(error);
                    }
                    let pending = UnconfirmedLaunch::Guest(Some(folder.clone()));
                    settle_launch(&pending, deadline.clone()).await?;
                }
            }
            CodexServiceProcess::Lasting {
                service: lasting,
                record_file,
                ..
            } if prior.drain => {
                let limit = *deadline.borrow();
                if !drain_lasting_service(
                    &service.dependencies.drains,
                    Arc::clone(lasting),
                    record_file.clone(),
                    limit,
                )
                .await
                .map_err(stop_error)?
                {
                    // Daemon shutdown called off an established drain. Leave its link alone.
                    *held = None;
                    return Ok(());
                }
            }
            CodexServiceProcess::Lasting {
                service: lasting,
                record_file,
                unpublished,
            } => {
                let file = record_file.clone();
                let stop = async {
                    let locked = match unpublished {
                        Some(initial) => Arc::clone(initial),
                        None => Arc::new(tokio::task::spawn_blocking(move || file.lock()).await??),
                    };
                    let limit = *deadline.borrow();
                    let grace = limit.map_or(SERVICE_STOP_GRACE, stop_grace_by);
                    lasting.stop(grace, &locked).await?;
                    let stopped = lasting.record().clone();
                    tokio::task::spawn_blocking(move || locked.remove_if_naming(&stopped)).await?
                };
                let limit = wait_for_shutdown(deadline.clone());
                tokio::select! {
                    biased;
                    () = limit => return Err(stop_error(io::Error::from(io::ErrorKind::TimedOut))),
                    result = stop => result.map_err(stop_error)?,
                }
            }
        }
        service.release_approvals(prior.approval_sequence);
        service.retire_personal_files();
        let prior = held
            .take()
            .expect("this stop held the launch lock through termination");
        let limit = *deadline.borrow();
        clear_home_socket_link(service, prior.physical_socket, limit).await;
        if let Some(earlier) = prior.earlier {
            earlier.restore(service);
        }
        Ok(())
    }
}

// An unanswered dispatch keeps its original receipt across stop attempts.
async fn settle_launch(
    pending: &UnconfirmedLaunch,
    deadline: StopDeadline,
) -> Result<(), CodexError> {
    let limit = Instant::now() + SERVICE_STOP_GRACE + KILL_REAP_SHARE;
    tokio::select! {
        biased;
        () = wait_for_shutdown(deadline) => {
            Err(stop_error(io::Error::from(io::ErrorKind::TimedOut)))
        }
        result = timeout_at(limit, pending.settle()) => {
            result.map_err(stop_error)?.map_err(stop_error)
        }
    }
}

// A terminal client can submit a turn after the last empty listing. Only Codex
// can close admission and wait for all admitted work without killing that turn.
async fn stop_managed(
    service: &CodexService,
    managed: &ManagedCodexService,
    drain: bool,
    mut deadline: StopDeadline,
) -> Result<(), CodexError> {
    if drain && deadline.borrow_and_update().is_none() {
        let (Some(guest), CodexListener::Guest(key)) =
            (&service.dependencies.guest, managed.listener())
        else {
            return Err(stop_error(io::Error::other("Missing Codex guest launch.")));
        };
        // A successful signal leaves the exit wait armed. Only an explicit daemon
        // shutdown can turn this wait into a bounded stop of the child tree.
        tokio::select! {
            biased;
            exit = managed.exited() => return exit.map(drop).map_err(stop_error),
            changed = deadline.changed() => changed.map_err(stop_error)?,
            Err(error) = hang_up_child(&service.dependencies.spawner, guest, key) => {
                return Err(stop_error(error));
            }
        }
    }
    let mut limit = Instant::now() + SERVICE_STOP_GRACE + KILL_REAP_SHARE;
    loop {
        if let Some(end) = *deadline.borrow_and_update() {
            limit = limit.min(end);
        }
        let until = limit - KILL_REAP_SHARE;
        tokio::select! {
            biased;
            Ok(()) = deadline.changed() => continue,
            result = managed.stop_until(until) => {
                match result {
                    Some(exit) => exit.map_err(stop_error)?,
                    None => timeout_at(limit, managed.exited()).await
                        .map_err(stop_error)?.map_err(stop_error)?,
                };
                return Ok(());
            }
        }
    }
}

async fn wait_for_shutdown(mut deadline: StopDeadline) {
    let end = deadline
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|end| *end);
    if let Some(end) = end {
        tokio::time::sleep_until(end).await;
    }
}

/// Marks the connection closed and bounds the handshake by any shutdown deadline.
pub(super) async fn close_connection(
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

/// Removes the dangling link of an ended service, leaving a link to a
/// replacement process in place.
pub(super) async fn clear_home_socket_link(
    service: &CodexService,
    physical_socket: Option<PathBuf>,
    deadline: Option<tokio::time::Instant>,
) {
    // Joined services own their own links. The distribution checks its own link under its lock.
    if service.dependencies.guest.is_some() || !service.has_owned_record() {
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
pub(in crate::service::supervisor) fn report_stop_failed(error: io::Error) {
    CodexTransportDiagnostic::TeardownStepFailed {
        step: CodexTeardownStep::ServiceStop,
        error: Box::new(error),
    }
    .report();
}
