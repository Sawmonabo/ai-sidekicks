//! The queue's one lock per session. Every hold of it first tries again to settle what an
//! interrupt's release left unsettled on the session, and each run's end an interrupt held back
//! that no interrupt holds any more; one that fails again is written to the service log and stays
//! for the next hold or the daemon's next start.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, Weak};

use futures::future::BoxFuture;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio::sync::watch;

use crate::error::QueueError;

/// Settles again the interrupt releases left unsettled on a session.
pub(crate) trait UnreleasedInterrupts: Send + Sync {
    /// Settles, under `hold`, each interrupt release the held session has left unsettled, clearing
    /// each record once settled, then each run's end an interrupt held back that no interrupt holds
    /// any more; one that fails again stays for the next hold. Fails with the first failure, every
    /// one tried and each later failure written to the service log.
    fn settle_unreleased<'call>(
        &'call self,
        hold: &'call KeyHold<'_, SessionId>,
    ) -> BoxFuture<'call, Result<(), QueueError>>;
}

/// The queue's per-session lock, never the session append lock: a withdraw waits under it.
pub(crate) struct QueueSessionLock {
    lock: KeyedLock<SessionId>,
    // Openings that cannot pass an earlier choice wait for a successful hold.
    deferred: Mutex<HashMap<SessionId, watch::Sender<()>>>,
    // The run queue, which settles the unsettled releases; handed over once it is built.
    unreleased: OnceLock<Weak<dyn UnreleasedInterrupts>>,
}

impl QueueSessionLock {
    /// A lock settling no release until [`QueueSessionLock::settle_with`] hands it the queue.
    pub(crate) fn new() -> Self {
        Self {
            lock: KeyedLock::new(),
            deferred: Mutex::default(),
            unreleased: OnceLock::new(),
        }
    }

    /// Hands over what settles the unsettled releases at each hold. Called once, by the run
    /// queue's construction.
    pub(crate) fn settle_with(&self, unreleased: Weak<dyn UnreleasedInterrupts>) {
        self.unreleased
            .set(unreleased)
            .expect("the run queue hands itself over once, at its construction");
    }

    /// Follow the next successful settlement under the lock that saw the failure.
    pub(crate) fn next_settlement(&self, hold: &KeyHold<'_, SessionId>) -> watch::Receiver<()> {
        lock(&self.deferred)
            .entry(*hold.key())
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe()
    }

    /// Release blocked openings when delivery stops. Their rows stay queued.
    pub(crate) fn close(&self) {
        lock(&self.deferred).clear();
    }

    /// Waits for `session_id` behind every caller that asked first and answers the hold once the
    /// session's unsettled releases and held-back run ends are settled again; one that fails again
    /// is written to the service log and stays for the next hold.
    pub(crate) async fn hold_session(&self, session_id: SessionId) -> KeyHold<'_, SessionId> {
        let (hold, settled) = self.hold_settled(session_id).await;
        if let Err(error) = settled {
            tracing::error!(
                session_id = %session_id,
                error = &error as &(dyn std::error::Error + 'static),
                "settling again what an interrupt's release left unsettled failed; the session's \
                 next hold settles it again"
            );
        }
        hold
    }

    /// Starting or moving a turn requires the priority and return choices to be settled first.
    pub(crate) async fn hold_checked(
        &self,
        session_id: SessionId,
    ) -> Result<KeyHold<'_, SessionId>, QueueError> {
        let (hold, settled) = self.hold_settled(session_id).await;
        settled?;
        Ok(hold)
    }

    /// A new caller may leave while waiting for the lock. Once acquired, finish
    /// the earlier callers' committed interrupt choices even if this caller leaves.
    pub(crate) async fn hold_before_commit(
        &self,
        session_id: SessionId,
        cancel: &AppendCancellation,
    ) -> Option<Result<KeyHold<'_, SessionId>, QueueError>> {
        let hold = cancel.prepare(self.lock.acquire(session_id)).await?;
        let settled = self.settle(&hold).await;
        if cancel.is_canceled() {
            return None;
        }
        Some(settled.map(|()| hold))
    }

    /// [`QueueSessionLock::hold_session`], answering how the settle of the unsettled releases went
    /// beside the hold.
    pub(crate) async fn hold_settled(
        &self,
        session_id: SessionId,
    ) -> (KeyHold<'_, SessionId>, Result<(), QueueError>) {
        let hold = self.lock.acquire(session_id).await;
        let settled = self.settle(&hold).await;
        (hold, settled)
    }

    async fn settle(&self, hold: &KeyHold<'_, SessionId>) -> Result<(), QueueError> {
        let Some(unreleased) = self.unreleased.get().and_then(Weak::upgrade) else {
            return Ok(());
        };
        unreleased.settle_unreleased(hold).await?;
        lock(&self.deferred).remove(hold.key());
        Ok(())
    }
}
