//! A caller's own live turn or in-flight wait keeps its agent alive. One watcher per working
//! handle follows the session log, with no polling or timer while the caller is busy.

use std::sync::Arc;

use sidekicks_agent::tools::bridge::AGENT_CLOSE_IDLE;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, AgentRunInterveneResponse, InterventionInterruptRequest,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::event_cursor::EventCursor;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_session::interventions::interrupt_queue::InterruptQueue as _;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::run::read::{RunRead, read_run_through, safe_run_version};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::log_service::EventReadAfterCursorRequest;
use tokio::sync::watch;
use tokio::time::Instant;

use super::handles::{BridgeHandleCloseReason, close_bridge_handle};
use super::{AgentBridge, BridgeResult, Peer};

/// The provider's explanation when a caller left its working agent unattended.
pub(super) fn timed_out(label: &str) -> String {
    format!(
        "{label} was closed: no wait was in flight and no turn was running for {} seconds.",
        AGENT_CLOSE_IDLE.as_secs()
    )
}

impl AgentBridge {
    pub(super) async fn run_read(&self, run_id: RunId) -> BridgeResult<RunRead> {
        read_run_through::<CallbackToolPortError>(&self.reads, run_id)
            .await?
            .ok_or_else(|| "the peer's run is no longer present".into())
    }

    /// Stops what is working, preserving its provider conversation.
    pub(super) async fn interrupt(&self, peer: &Peer) -> BridgeResult<bool> {
        let run_id = peer.run_id;
        let mut run = self.run_read(run_id).await?;
        if run.state == RunState::Queued {
            if self.queue()?.stop_queued_child(run_id).await? {
                return Ok(true);
            }
            run = self.run_read(run_id).await?;
        }
        if run.state.is_terminal() {
            return Ok(false);
        }
        let request =
            AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::ReturnToDraft {
                target_run_id: run_id,
                expected_run_version: safe_run_version(run.version),
                client_idempotency_key: mint_client_key(),
                reason: None,
                deliver_first: None,
            });
        let service = self
            .interventions
            .upgrade()
            .ok_or("the daemon has stopped")?;
        let response = service
            .apply_intervention(
                request,
                InterventionActor::Daemon(DaemonInterventionActor::Value),
            )
            .await?;
        match response {
            AgentRunInterveneResponse::Applied { .. }
            | AgentRunInterveneResponse::Degraded { .. } => Ok(true),
            AgentRunInterveneResponse::Rejected {
                rejection_reason, ..
            } => Err(rejection_reason.as_str().to_owned().into()),
            AgentRunInterveneResponse::Failed { failure_reason, .. } => {
                Err(failure_reason.as_str().to_owned().into())
            }
            AgentRunInterveneResponse::Requested { .. }
            | AgentRunInterveneResponse::Accepted { .. }
            | AgentRunInterveneResponse::Expired { .. } => {
                Err("the provider did not confirm the stop".into())
            }
        }
    }

    /// The run lifecycle releases the conversation when its turn ends.
    pub(super) async fn close(
        &self,
        peer: &Peer,
        reason: BridgeHandleCloseReason,
    ) -> BridgeResult<()> {
        if reason != BridgeHandleCloseReason::SessionEnded {
            self.interrupt(peer).await?;
        }
        close_bridge_handle(
            &self.writer,
            peer.session_id,
            peer.handle.number,
            reason,
            &WireInstant::now(),
        )
        .await?;
        lock(&self.callers.0).remove(&peer.key());
        Ok(())
    }

    /// A new task replaces the old watcher. Dropping its sender cancels the old timer.
    pub(super) fn watch(self: &Arc<Self>, peer: Peer, before: EventCursor) {
        let key = peer.key();
        let (sender, waits) = watch::channel(0);
        lock(&self.callers.0).insert(key, sender);
        let bridge = Arc::clone(self);
        tokio::spawn(async move {
            let result = bridge.follow(&peer, before, waits.clone()).await;
            if let Err(error) = result {
                tracing::error!(run_id = %peer.run_id, error = error.as_ref() as &(dyn std::error::Error + 'static), "watching a bridged agent failed");
            }
            let mut callers = lock(&bridge.callers.0);
            if callers
                .get(&key)
                .is_some_and(|sender| sender.subscribe().same_channel(&waits))
            {
                callers.remove(&key);
            }
        });
    }

    async fn follow(
        &self,
        peer: &Peer,
        mut cursor: EventCursor,
        mut waits: watch::Receiver<usize>,
    ) -> BridgeResult<()> {
        let session_id = peer.session_id;
        let mut changes = self.log.change_count(&session_id);
        let mut waking = self.scheduler.on_wake();
        let mut caller = self.run_read(peer.parent).await?.state;
        let mut deadline = None;
        loop {
            if self.stop.is_cancelled() || waits.has_changed().is_err() {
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
                        return self
                            .close(peer, BridgeHandleCloseReason::SessionEnded)
                            .await;
                    }
                    if event.payload.get("runId").and_then(|id| id.as_str())
                        != Some(peer.parent.text().as_str())
                    {
                        continue;
                    }
                    if kind == Some(SessionEventType::AgentRunFailed)
                        && event.payload.get("processExit").is_some()
                    {
                        return self
                            .close(peer, BridgeHandleCloseReason::CallerExited)
                            .await;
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
                self.interrupt(peer).await?;
                return Ok(());
            }
            if self.run_read(peer.run_id).await?.state.is_terminal() {
                return Ok(());
            }
            if !caller.is_terminal() || *waits.borrow_and_update() != 0 {
                deadline = None;
            } else {
                deadline.get_or_insert_with(|| Instant::now() + AGENT_CLOSE_IDLE);
            }
            tokio::select! {
                biased;
                () = self.stop.cancelled() => return Ok(()),
                changed = waits.changed() => if changed.is_err() { return Ok(()); },
                wake = waking.recv() => {
                    if matches!(wake, Err(tokio::sync::broadcast::error::RecvError::Closed)) {return Ok(());}
                    deadline = None;
                },
                changed = changes.changed() => if changed.is_err() { return Ok(()); },
                () = async { if let Some(at) = deadline { tokio::time::sleep_until(at).await; } }, if deadline.is_some() => {
                    if !self.run_read(peer.run_id).await?.state.is_terminal() {
                        self.close(peer, BridgeHandleCloseReason::CloseClockRanOut).await?;
                    }
                    return Ok(());
                }
            }
        }
    }
}
