//! A caller's own live turn or in-flight wait keeps its agent alive. One watcher per working
//! handle follows the session log, with no polling or timer while the caller is busy.

use std::sync::Arc;

use sidekicks_agent::tools::bridge::AGENT_CLOSE_IDLE;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::event_cursor::EventCursor;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_session::agent_tree::live_bridge_runs;
use sidekicks_session::agent_tree::sweep::stops::{StopAnswer, stop_child_run};
use sidekicks_session::run::read::{RunRead, read_run_through};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::retry::waits::retry_wait;
use sidekicks_std::settle_all::DescribeEach;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::EventReadAfterCursorRequest;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::handles::{BridgeHandleCloseReason, close_bridge_handle};
use super::{AgentBridge, BridgeResult, Caller, Peer};

#[derive(Debug, thiserror::Error)]
#[error("{}. {}. The handle remains open.", confirmed(*.stopped), DescribeEach(.reasons))]
struct StopFailures {
    stopped: usize,
    reasons: Vec<String>,
    can_retry: bool,
}

/// What a stop or close achieved on the selected handle.
pub(super) enum StopOutcome {
    Stopped,
    Idle,
    Closed,
    Canceled,
}

#[derive(Debug, thiserror::Error)]
#[error("{}. Closing the handle failed. {source}", confirmed(*.stopped))]
struct CloseFailure {
    stopped: usize,
    source: CallbackToolPortError,
}

impl StopFailures {
    // Only a wholly unissued request is a refusal. Earlier receipts and
    // failures belong to the caller even when the next action loses authority.
    fn canceled(mut self, unissued: usize) -> BridgeResult<StopOutcome> {
        if self.stopped == 0 && self.reasons.is_empty() {
            return Ok(StopOutcome::Canceled);
        }
        self.can_retry = false;
        self.reasons.push(match unissued {
            0 => "The call ended before the handle could close".to_owned(),
            1 => "The call ended before the last stop was sent".to_owned(),
            count => format!("The call ended before the last {count} stops were sent"),
        });
        Err(self.into())
    }
}

fn confirmed(stopped: usize) -> String {
    match stopped {
        0 => "No stops were confirmed".to_owned(),
        1 => "Stopped one run".to_owned(),
        count => format!("Stopped {count} runs"),
    }
}

/// The provider's explanation when a caller left its working agent unattended.
pub(super) fn timed_out(label: &str) -> String {
    format!(
        "{label} was closed: no wait was in flight and no turn was running for {} seconds.",
        AGENT_CLOSE_IDLE.as_secs()
    )
}

impl AgentBridge {
    /// The state and version of a watched run. Fails if the run cannot be read.
    pub(super) async fn run_read(&self, run_id: RunId) -> BridgeResult<RunRead> {
        read_run_through::<CallbackToolPortError>(&self.reads, run_id)
            .await?
            .ok_or_else(|| "the peer's run is no longer present".into())
    }

    async fn live_runs(&self, peer: &Peer) -> BridgeResult<Vec<RunId>> {
        let session = peer.session_id;
        let agent = peer.handle.bridged_agent_id;
        let bound = self.bound(session);
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, CallbackToolPortError>(live_bridge_runs(reader, session, agent, bound)?)
            })
            .await
    }

    /// Stop queued follow-ups before their parent can release them. Each stop
    /// and the final close need the caller's grant until accepted. A failure
    /// leaves earlier stops in force and the handle open for inspection.
    pub(super) async fn stop(
        &self,
        peer: &Peer,
        close: Option<BridgeHandleCloseReason>,
        cancel: Option<&AppendCancellation>,
    ) -> BridgeResult<StopOutcome> {
        let mut report = StopFailures {
            stopped: 0,
            reasons: Vec::new(),
            can_retry: true,
        };
        if close != Some(BridgeHandleCloseReason::SessionEnded) {
            let service = self
                .interventions
                .upgrade()
                .ok_or("the daemon has stopped")?;
            let actor = InterventionActor::Daemon(DaemonInterventionActor::Value);
            let mut runs = self.live_runs(peer).await?.into_iter();
            while let Some(run) = runs.next() {
                match stop_child_run(&self.reads, &service, run, &actor, cancel.cloned()).await {
                    StopAnswer::Stopped(_) => report.stopped += 1,
                    StopAnswer::StoppedWithCleanupFailure(_) => {
                        report.stopped += 1;
                        report.can_retry = false;
                        report
                            .reasons
                            .push("Releasing resources after a stop failed".to_owned());
                    }
                    StopAnswer::Canceled => return report.canceled(1 + runs.len()),
                    StopAnswer::AlreadyEnded => {}
                    StopAnswer::Retryable(error) => report.reasons.push(error),
                    StopAnswer::Failed(error) => {
                        report.can_retry = false;
                        report.reasons.push(error);
                    }
                }
            }
            if !report.reasons.is_empty() {
                return Err(report.into());
            }
        }
        let Some(reason) = close else {
            return Ok(if report.stopped == 0 {
                StopOutcome::Idle
            } else {
                StopOutcome::Stopped
            });
        };
        if report.stopped == 0 && reason == BridgeHandleCloseReason::CloseClockRanOut {
            return Ok(StopOutcome::Idle);
        }
        match self.close(peer, reason, cancel).await {
            Ok(true) => Ok(StopOutcome::Closed),
            Ok(false) => report.canceled(0),
            Err(source) => Err(CloseFailure {
                stopped: report.stopped,
                source,
            }
            .into()),
        }
    }

    // After release, the daemon owns the close through the handle write.
    async fn close(
        &self,
        peer: &Peer,
        reason: BridgeHandleCloseReason,
        cancel: Option<&AppendCancellation>,
    ) -> BridgeResult<bool> {
        if !self
            .queue()?
            .admission()
            .release_bridge(peer.session_id, peer.handle.bridged_agent_id, cancel)
            .await?
        {
            return Ok(false);
        }
        close_bridge_handle(
            &self.writer,
            peer.session_id,
            peer.handle.number,
            reason,
            &WireInstant::now(),
        )
        .await?;
        lock(&self.callers.active).remove(&peer.key());
        Ok(true)
    }

    /// A follow-up replaces the old timer and keeps waits already in flight on the handle.
    pub(super) fn watch(self: &Arc<Self>, peer: Peer, before: EventCursor) {
        let key = peer.key();
        let sender = self
            .callers
            .waits(key)
            .unwrap_or_else(|| watch::channel(0).0);
        let waits = sender.subscribe();
        let replaced = CancellationToken::new();
        lock(&self.callers.active).insert(
            key,
            Caller {
                waits: sender,
                _watcher: replaced.clone().drop_guard(),
            },
        );
        let bridge = Arc::clone(self);
        tokio::spawn(async move {
            let result = bridge.follow(&peer, before, waits, &replaced).await;
            if let Err(error) = result {
                tracing::error!(
                    run_id = %peer.run_id,
                    error = error.as_ref() as &(dyn std::error::Error + 'static),
                    "watching a bridged agent failed, leaving the handle open"
                );
            }
            let mut callers = lock(&bridge.callers.active);
            if !replaced.is_cancelled() {
                callers.remove(&key);
            }
        });
    }

    async fn follow(
        &self,
        peer: &Peer,
        mut cursor: EventCursor,
        mut waits: watch::Receiver<usize>,
        replaced: &CancellationToken,
    ) -> BridgeResult<()> {
        let session_id = peer.session_id;
        let mut changes = self.log.change_count(&session_id);
        let mut waking = self.scheduler.on_wake();
        let mut caller = self.run_read(peer.parent).await?.state;
        let mut deadline = None;
        let reason = 'watch: loop {
            if self.stop.is_cancelled() || replaced.is_cancelled() {
                return Ok(());
            }
            changes.borrow_and_update();
            loop {
                let page = self
                    .log
                    .read_after_cursor(EventReadAfterCursorRequest {
                        session_id,
                        after_cursor: Some(cursor),
                        limit: None,
                    })
                    .await?;
                cursor = page.next_cursor;
                for event in page.events {
                    let kind = SessionEventType::from_wire_name(event.event_type.as_str());
                    if kind == Some(SessionEventType::SessionClosed) {
                        break 'watch Some(BridgeHandleCloseReason::SessionEnded);
                    }
                    if event.payload.get("runId").and_then(|id| id.as_str())
                        != Some(peer.parent.text().as_str())
                    {
                        continue;
                    }
                    if kind == Some(SessionEventType::AgentRunFailed)
                        && event.payload.get("processExit").is_some()
                    {
                        break 'watch Some(BridgeHandleCloseReason::CallerExited);
                    }
                    if let Some(state) = event
                        .payload
                        .get("newState")
                        .and_then(|state| state.as_str())
                        && let Ok(next) = serde_json::from_value::<RunState>(state.into())
                    {
                        caller = next;
                    }
                }
                if !page.has_more {
                    break;
                }
            }
            if matches!(caller, RunState::Stopped | RunState::Interrupted) {
                break None;
            }
            if self.run_read(peer.run_id).await?.state.is_terminal()
                && self.live_runs(peer).await?.is_empty()
            {
                return Ok(());
            }
            // Only changed() consumes wait notifications. Even a wait that began and ended
            // during the log read must restart the idle period.
            if !caller.is_terminal() || *waits.borrow() != 0 {
                deadline = None;
            } else {
                deadline.get_or_insert_with(|| Instant::now() + AGENT_CLOSE_IDLE);
            }
            tokio::select! {
                biased;
                () = self.stop.cancelled() => return Ok(()),
                () = replaced.cancelled() => return Ok(()),
                changed = waits.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    deadline = None;
                },
                wake = waking.recv() => {
                    if matches!(wake, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        return Ok(());
                    }
                    deadline = None;
                },
                () = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at).await;
                    }
                }, if deadline.is_some() => {
                    let idle = Some(BridgeHandleCloseReason::CloseClockRanOut);
                    if self.stop_unattended(peer, idle, &mut waits, replaced).await? {
                        return Ok(());
                    }
                    deadline = None;
                },
                changed = changes.changed() => if changed.is_err() { return Ok(()); },
            }
        };
        self.stop_unattended(peer, reason, &mut waits, replaced)
            .await?;
        Ok(())
    }

    // A new wait disarms an idle close, even during a retry. A caller's stop or exit still
    // takes effect immediately. Never send a second interrupt while the first is outstanding.
    async fn stop_unattended(
        &self,
        peer: &Peer,
        reason: Option<BridgeHandleCloseReason>,
        waits: &mut watch::Receiver<usize>,
        replaced: &CancellationToken,
    ) -> BridgeResult<bool> {
        let idle = reason == Some(BridgeHandleCloseReason::CloseClockRanOut);
        let mut failed_tries = 0;
        loop {
            let result = {
                let _hold = self.callers.operations.acquire(peer.key()).await;
                if replaced.is_cancelled() || self.stop.is_cancelled() {
                    return Ok(true);
                }
                if idle && (waits.has_changed()? || *waits.borrow() != 0) {
                    return Ok(false);
                }
                self.stop(peer, reason, None).await
            };
            let Err(error) = result else {
                return Ok(true);
            };
            let can_retry = error
                .downcast_ref::<StopFailures>()
                .is_some_and(|failures| failures.can_retry);
            if !can_retry {
                return Err(error);
            }
            let delay = retry_wait(failed_tries);
            failed_tries = failed_tries.saturating_add(1);
            tracing::warn!(
                run_id = %peer.run_id,
                error = error.as_ref() as &(dyn std::error::Error + 'static),
                "retrying the stop of an unattended agent"
            );
            tokio::select! {
                () = self.stop.cancelled() => return Ok(true),
                () = replaced.cancelled() => return Ok(true),
                changed = waits.changed(), if idle => return Ok(changed.is_err()),
                () = tokio::time::sleep(delay) => {}
            }
        }
    }
}
