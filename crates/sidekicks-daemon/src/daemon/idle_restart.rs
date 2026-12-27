//! A local update owns one wait. No work is refused until the final idle decision.
//! The feed stays on the gateway's lane until its last frame is written or the peer goes away.

use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::{BoxFuture, select_all};
use sidekicks_contracts::daemon::idle_restart::{
    DaemonIdleRestartMode, DaemonIdleRestartNotification, DaemonIdleRestartSubscribe,
    DaemonWorkInFlight,
};
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::session::controls::methods::TerminalProviderSessionState;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::in_flight_mutations::{InFlightMutations, RecordedCallId};
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_shell::table::ShellTable;
use sidekicks_shell::table::restart::ShellRestart;
use sidekicks_std::retry::waits::retry_wait;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::database::writer::messages::CommitPosition;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendAdmission;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::daemon::lifecycle_methods::{LifecycleMethodsDeps, ServingAdmission};
use crate::daemon::process::stop::DaemonStopReason;
use crate::ipc::handlers::driver::DriverMethodSources;

mod work;

struct Sources {
    admission: Arc<AppendAdmission>,
    writer: Arc<DatabaseWriter>,
    drivers: Arc<DriverMethodSources>,
    shells: Arc<ShellTable>,
    accept_stop: Arc<dyn Fn(DaemonStopReason) + Send + Sync>,
}

struct RestartWait {
    permit: Option<OwnedSemaphorePermit>,
    mode: Option<DaemonIdleRestartMode>,
    sources: Arc<Sources>,
    calls: Arc<InFlightMutations>,
    commits: watch::Receiver<CommitPosition>,
    starting: watch::Receiver<usize>,
    terminal_changes: watch::Receiver<()>,
    provider_change: Option<BoxFuture<'static, ()>>,
    provider_count: usize,
    shells: Option<ShellRestart>,
    folder_retry: Option<tokio::time::Instant>,
    folder_failures: usize,
    sent: Option<DaemonWorkInFlight>,
    closed: bool,
}

/// Register on the serving socket only. The repairing socket has no queue or drivers.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    calls: ServingAdmission,
    lifecycle: &LifecycleMethodsDeps,
    log: &EventLogService,
    writer: &Arc<DatabaseWriter>,
    drivers: &Arc<DriverMethodSources>,
    shells: &Arc<ShellTable>,
) -> Result<(), RegistrationError> {
    let sources = Arc::new(Sources {
        admission: log.track_admission(work::starts_work),
        writer: Arc::clone(writer),
        drivers: Arc::clone(drivers),
        shells: Arc::clone(shells),
        accept_stop: Arc::clone(&lifecycle.accept_stop),
    });
    let available = Arc::new(Semaphore::new(1));
    builder.register_subscription::<DaemonIdleRestartSubscribe, _>(
        move |request, _, subscription_id| {
            let permit = Arc::clone(&available).try_acquire_owned();
            let calls = calls.get().and_then(Weak::upgrade);
            let sources = Arc::clone(&sources);
            async move {
                let feed: Box<dyn Feed<Emission = DaemonIdleRestartNotification>> =
                    Box::new(RestartWait {
                        permit: Some(permit.map_err(|_| HandlerError::Canceled)?),
                        mode: request.mode,
                        commits: sources.writer.follow_commits(),
                        starting: sources.admission.starting(),
                        terminal_changes: sources.shells.restart_changes(),
                        sources,
                        calls: calls.ok_or(HandlerError::Canceled)?,
                        provider_change: None,
                        provider_count: 0,
                        shells: None,
                        folder_retry: None,
                        folder_failures: 0,
                        sent: None,
                        closed: false,
                    });
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

impl RestartWait {
    // Arm each watch before its reading. A run commit never makes a request to a provider
    // or asks a distribution for the shell's folder again.
    async fn refresh_terminals(&mut self) -> Result<(), HandlerError> {
        if self.provider_change.is_none() {
            let sources = &self.sources.drivers;
            let changes = sources
                .providers
                .drivers()
                .map(|(_, driver)| driver.when_terminal_sessions_change())
                .collect::<Vec<_>>();
            self.provider_change = Some(
                async move {
                    if changes.is_empty() {
                        std::future::pending::<()>().await;
                    }
                    drop(select_all(changes).await);
                }
                .boxed(),
            );
            self.provider_count = sources
                .directory
                .read_shared_service_sessions()
                .await?
                .iter()
                .filter(|row| row.state == TerminalProviderSessionState::Working)
                .count();
        }
        if self.shells.is_none() || changed(&self.terminal_changes)? {
            self.terminal_changes.mark_unchanged();
            let shells = self.sources.shells.prepare_restart().await;
            // Only a failed read at an empty prompt can clear without an activity
            // notification. Other commits must neither restart nor defer this wait.
            self.folder_retry = if shells.folder_unavailable() {
                let next = tokio::time::Instant::now() + retry_wait(self.folder_failures);
                self.folder_failures = self.folder_failures.saturating_add(1);
                Some(next)
            } else {
                self.folder_failures = 0;
                None
            };
            self.shells = Some(shells);
        }
        Ok(())
    }

    async fn wait_for_change(&mut self) -> Result<(), HandlerError> {
        let provider = self
            .provider_change
            .as_mut()
            .expect("the reading armed its watch");
        tokio::select! {
            result = self.commits.changed() => result.map_err(|_| HandlerError::Canceled)?,
            result = self.starting.changed() => result.map_err(|_| HandlerError::Canceled)?,
            result = self.terminal_changes.changed() => {
                result.map_err(|_| HandlerError::Canceled)?;
                self.shells = None;
            }
            () = provider => self.provider_change = None,
            () = async {
                if let Some(at) = self.folder_retry { tokio::time::sleep_until(at).await; }
            }, if self.folder_retry.is_some() => self.shells = None,
        }
        Ok(())
    }

    async fn read_next(
        &mut self,
        gate: &dyn SendGate,
    ) -> Result<DaemonIdleRestartNotification, HandlerError> {
        loop {
            let calls = self.calls.position().ok_or(HandlerError::Canceled)?;
            let admission = self
                .sources
                .admission
                .position()
                .ok_or(HandlerError::Canceled)?;
            // Include every start already admitted, even if the caller stopped waiting.
            self.sources.writer.flush().await;
            self.commits.mark_unchanged();
            self.refresh_terminals().await?;
            let destinations = work::read(&self.sources.drivers.pool).await?;
            let shells = self.shells.as_ref().expect("shells read before closing");
            let terminal_count = shells.blocker_count();
            if !destinations.titles.as_slice().is_empty()
                || self.provider_count != 0
                || terminal_count != 0
            {
                let waiting_on = DaemonWorkInFlight {
                    titles: destinations.titles,
                    more_count: destinations.more_count,
                    terminal_provider_session_count: SafeInt::from_usize(self.provider_count),
                    terminal_count: SafeInt::from_usize(terminal_count),
                };
                if self.sent.as_ref() != Some(&waiting_on) {
                    if self.mode == Some(DaemonIdleRestartMode::IfIdle) {
                        self.permit.take();
                    } else {
                        self.sent = Some(waiting_on.clone());
                    }
                    return Ok(DaemonIdleRestartNotification::Waiting { waiting_on });
                }
                self.wait_for_change().await?;
                continue;
            }
            // Refresh the lane after the reads and before the irreversible decision.
            gate.ready().await.map_err(|_| HandlerError::Canceled)?;
            // Check a driver notification that raced the read without consuming a later one.
            if self
                .provider_change
                .as_mut()
                .is_some_and(|watch| watch.now_or_never().is_some())
            {
                self.provider_change = None;
                continue;
            }
            if *self.starting.borrow_and_update() != 0 {
                self.wait_for_change().await?;
                continue;
            }
            if self.commit_if_current(calls, admission)? {
                if self.closed {
                    return Ok(DaemonIdleRestartNotification::Closed {});
                }
                self.permit.take();
                return Ok(DaemonIdleRestartNotification::Ready {});
            }
            let current = Arc::clone(&self.calls);
            tokio::select! {
                () = current.wait_for_pending(None) => {}
                change = self.wait_for_change() => change?,
            }
        }
    }

    // No await or user callback under this guard. A stale reading lets admission
    // continue. Each new call, including a terminal write, takes this same gate.
    fn commit_if_current(
        &mut self,
        calls: RecordedCallId,
        admission: u64,
    ) -> Result<bool, HandlerError> {
        let Some(idle) = self.calls.idle_at(calls) else {
            return Ok(false);
        };
        if changed(&self.terminal_changes)?
            || self
                .shells
                .as_ref()
                .is_none_or(|shells| !shells.is_current())
        {
            self.shells = None;
            return Ok(false);
        }
        if self.mode == Some(DaemonIdleRestartMode::Prepare) {
            return Ok(self.sources.admission.position() == Some(admission));
        }
        if self.sources.admission.close_at(admission) {
            idle.close();
            self.closed = true;
        }
        Ok(self.closed)
    }
}

fn changed(receiver: &watch::Receiver<()>) -> Result<bool, HandlerError> {
    receiver.has_changed().map_err(|_| HandlerError::Canceled)
}

impl Feed for RestartWait {
    type Emission = DaemonIdleRestartNotification;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            if self.closed || self.permit.is_none() || gate.ready().await.is_err() {
                return Ok(None);
            }
            self.read_next(gate).await.map(Some)
        }
        .boxed()
    }
}

impl Drop for RestartWait {
    fn drop(&mut self) {
        // Cancellation before the atomic close simply releases the permit. After it, the
        // gateway owns the feed through its lane's final write, including a lost connection.
        if self.closed {
            (self.sources.accept_stop)(DaemonStopReason::Restart);
        }
    }
}
