//! A bridge call can hold the foreground without running a command. Its control lives only
//! as long as that particular wait, while a released child's mark follows its own run.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::command::{BridgeWait, BridgeWaitId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::{RunningCommandSets, SessionCommands};

#[derive(Default)]
pub(super) struct BridgeWaits {
    calls: HashMap<BridgeWaitId, PendingWait>,
    background: HashSet<RunId>,
}

struct PendingWait {
    target: BridgeWait,
    offered: bool,
    until: Instant,
    request: Option<oneshot::Sender<oneshot::Sender<()>>>,
}

/// Dropping the blocking part of the call withdraws its control, including on cancellation.
pub struct BridgeWaitRegistration<'a> {
    running: &'a RunningCommandSets,
    session: SessionId,
    id: BridgeWaitId,
    request: oneshot::Receiver<oneshot::Sender<()>>,
}

/// A bridge wait returns when the child ends, pauses or needs the person.
pub fn should_wait_for_child(state: RunState) -> bool {
    !state.is_terminal()
        && !matches!(
            state,
            RunState::WaitingForInput | RunState::WaitingForApproval | RunState::Paused
        )
}

impl RunningCommandSets {
    /// Reserve before reading the child so a committed ending can retire the call during the
    /// read. No control appears until the caller actually blocks.
    pub fn prepare_bridge_wait(
        &self,
        session: SessionId,
        caller_run_id: RunId,
        child_run_id: RunId,
        until: Instant,
    ) -> BridgeWaitRegistration<'_> {
        let wait_id = BridgeWaitId::try_from(mint_uuid_v7()).expect("a minted UUID is a wait id");
        let (send, request) = oneshot::channel();
        self.lock().entry(session).or_default().waits.calls.insert(
            wait_id,
            PendingWait {
                target: BridgeWait {
                    wait_id,
                    caller_run_id,
                    child_run_id,
                },
                offered: false,
                until,
                request: Some(send),
            },
        );
        BridgeWaitRegistration {
            running: self,
            session,
            id: wait_id,
            request,
        }
    }

    /// Only the original waiting call can accept this move. A late or duplicate request
    /// cannot reach another call, even on the same two runs.
    pub async fn release_bridge_wait(&self, session: SessionId, wait: BridgeWait) -> bool {
        let request = self
            .lock()
            .get_mut(&session)
            .and_then(|commands| commands.waits.calls.get_mut(&wait.wait_id))
            .filter(|call| call.target == wait && call.is_foreground(Instant::now()))
            .and_then(|call| call.request.take());
        let Some(request) = request else { return false };
        let (receipt, accepted) = oneshot::channel();
        request.send(receipt).is_ok() && accepted.await.is_ok()
    }
}

impl BridgeWaitRegistration<'_> {
    fn offer(&self) {
        let mut sessions = self.running.lock();
        if let Some(commands) = sessions.get_mut(&self.session)
            && let Some(call) = commands.waits.calls.get_mut(&self.id)
            && !call.offered
            && Instant::now() < call.until
        {
            call.offered = true;
            commands.waits.background.remove(&call.target.child_run_id);
            commands.publish_commands();
        }
    }

    /// Accept while both runs and the calling grant are still current. An ending or rollback
    /// closes the channel and lets the original call read its usual answer.
    pub async fn released(&mut self, current: impl FnOnce() -> bool) -> bool {
        self.offer();
        let Ok(receipt) = (&mut self.request).await else {
            return false;
        };
        if !current() {
            return false;
        }
        let mut sessions = self.running.lock();
        let Some(commands) = sessions.get_mut(&self.session) else {
            return false;
        };
        let Some(call) = commands.waits.calls.remove(&self.id) else {
            return false;
        };
        let child = call.target.child_run_id;
        let now = Instant::now();
        let accepted = call.is_foreground(now);
        if accepted
            && !commands
                .waits
                .calls
                .values()
                .any(|other| other.target.child_run_id == child && other.is_foreground(now))
        {
            commands.waits.background.insert(child);
        }
        commands.publish_commands();
        drop(sessions);
        // The caller already accepted the move even if the requesting window has closed.
        if accepted && receipt.send(()).is_err() {
            tracing::debug!("the window closed before receiving the wait release");
        }
        accepted
    }
}

impl Drop for BridgeWaitRegistration<'_> {
    fn drop(&mut self) {
        let mut sessions = self.running.lock();
        if let Some(commands) = sessions.get_mut(&self.session)
            && commands
                .waits
                .calls
                .remove(&self.id)
                .is_some_and(|call| call.offered)
        {
            commands.publish_commands();
        }
        SessionCommands::prune(&mut sessions, self.session);
    }
}

impl BridgeWaits {
    pub(super) fn is_empty(&self) -> bool {
        self.calls.is_empty() && self.background.is_empty()
    }

    pub(super) fn foreground(&self) -> Vec<BridgeWait> {
        let now = Instant::now();
        self.calls
            .values()
            .filter(|call| call.is_foreground(now))
            .map(|call| call.target)
            .collect()
    }

    pub(super) fn background(&self) -> Vec<RunId> {
        self.background.iter().copied().collect()
    }

    // A pause or question ends waits on this run. Only an ending also withdraws waits
    // made by this run and clears the person's earlier move to the background.
    pub(super) fn retire_waits(&mut self, run: RunId, run_ended: bool) -> bool {
        let mut changed = run_ended && self.background.remove(&run);
        self.calls.retain(|_, call| {
            let ended =
                call.target.child_run_id == run || (run_ended && call.target.caller_run_id == run);
            changed |= ended && call.offered;
            !ended
        });
        changed
    }
}

impl PendingWait {
    fn is_foreground(&self, now: Instant) -> bool {
        self.offered && now < self.until
    }
}
