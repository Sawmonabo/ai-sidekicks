//! Each session's run changes as the run engine and the driver report them: a run's state moved,
//! the session closed, or its provider process gone. A held compaction the driver refused for now
//! waits on them, never on a timer.

use std::collections::HashMap;
use std::sync::Mutex;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

/// The signal of each session that one of its runs or its process changed, held only while
/// something follows it.
#[derive(Default)]
pub(crate) struct SessionRunChanges {
    senders: Mutex<HashMap<SessionId, watch::Sender<()>>>,
}

impl SessionRunChanges {
    /// A receiver whose `changed` answers at the session's first change after this call, or once
    /// the session closes.
    pub(crate) fn follow(&self, session_id: SessionId) -> watch::Receiver<()> {
        let mut senders = lock(&self.senders);
        senders.retain(|_, sender| sender.receiver_count() > 0);
        senders
            .entry(session_id)
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe()
    }

    /// Wakes everything following `session_id`.
    pub(crate) fn raise(&self, session_id: SessionId) {
        if let Some(sender) = lock(&self.senders).get(&session_id) {
            sender.send_replace(());
        }
    }

    /// Wakes everything following `session_id`, which closed, and forgets it.
    pub(crate) fn close(&self, session_id: SessionId) {
        // Dropping the sender ends every follower's wait.
        lock(&self.senders).remove(&session_id);
    }
}
