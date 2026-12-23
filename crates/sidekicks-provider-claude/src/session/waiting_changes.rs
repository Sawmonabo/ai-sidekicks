//! The changes to a session's level and rules its process has not taken, reported to the session
//! record: each process's list where it differs from the one the record shows, and an empty list
//! once the process that reported one ends. Reports go one at a time, each read when its turn
//! comes, so a later list never lands before an earlier one, and a process that ended clears only
//! a list it reported, never one a later process of the session reported since.

use std::collections::HashMap;
use std::sync::Arc;

use sidekicks_contracts::session::controls::events::{
    SessionWaitingChange, SessionWaitingChangesChangedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::run::delivery::{InboundDelivery, SessionScopedRow};
use tokio::sync::Mutex;

use crate::delivery::claude_delivery_origin;
use crate::delivery::stream::ClaudeSessionStreams;
use crate::session::state::LiveClaudeSession;

/// The lists every session's record shows, and the reports that change them.
pub(crate) struct ClaudeWaitingChanges {
    dispatch: Arc<dyn InboundDispatch>,
    streams: Arc<ClaudeSessionStreams>,
    // The list each session's record shows, with the process that reported it; absent where empty.
    shown: Mutex<HashMap<SessionId, ClaudeShownChanges>>,
}

// A non-empty list a session's record shows, and the process it is of.
struct ClaudeShownChanges {
    process_identity: ProviderProcessIdentity,
    waiting_changes: Vec<SessionWaitingChange>,
}

impl ClaudeWaitingChanges {
    /// Reports through `dispatch`, which writes each list on its session's record.
    pub(crate) fn new(
        dispatch: Arc<dyn InboundDispatch>,
        streams: Arc<ClaudeSessionStreams>,
    ) -> Self {
        Self {
            dispatch,
            streams,
            shown: Mutex::default(),
        }
    }

    /// Reports the changes `live`'s process has not taken where they differ from what the
    /// session's record shows; a report the record refused is logged, and the next report tries
    /// again.
    pub(crate) async fn report(&self, live: &LiveClaudeSession) {
        let mut shown = self.shown.lock().await;
        let shown_changes = shown
            .get(&live.session_id)
            .map_or(&[][..], |shown| &shown.waiting_changes[..]);
        let Some(waiting_changes) = live.launch_held.changed_waiting_list(shown_changes, || {
            self.streams
                .get(live.session_id)
                .is_some_and(|stream| stream.has_background_work())
        }) else {
            return;
        };
        if !self.send(live.session_id, waiting_changes.clone()).await {
            return;
        }
        if waiting_changes.is_empty() {
            shown.remove(&live.session_id);
        } else {
            shown.insert(
                live.session_id,
                ClaudeShownChanges {
                    process_identity: live.process_identity,
                    waiting_changes,
                },
            );
        }
    }

    /// Clears the list `live`'s process reported, once the process has ended: by its owed
    /// relaunch, a close, a sleep, a crash or a move to another account or build.
    pub(crate) async fn clear_ended(&self, live: &LiveClaudeSession) {
        let mut shown = self.shown.lock().await;
        let is_own = shown
            .get(&live.session_id)
            .is_some_and(|shown| shown.process_identity == live.process_identity);
        if is_own && self.send(live.session_id, Vec::new()).await {
            shown.remove(&live.session_id);
        }
    }

    // Writes `waiting_changes` on the session's record; `false` where the record refused it.
    async fn send(
        &self,
        session_id: SessionId,
        waiting_changes: Vec<SessionWaitingChange>,
    ) -> bool {
        let row = SessionScopedRow::WaitingChangesChanged(SessionWaitingChangesChangedPayload {
            session_id,
            waiting_changes,
        });
        dispatch_delivery(
            &*self.dispatch,
            claude_delivery_origin(None, None),
            InboundDelivery::SessionEvent { row },
        )
        .await
        .is_some()
    }
}
