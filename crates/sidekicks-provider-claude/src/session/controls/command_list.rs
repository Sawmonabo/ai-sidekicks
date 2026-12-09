//! The follow of a session's command list: the list its live process declared, else the list read
//! at rest, then each list the process declares, a live list never replaced by an answer at rest
//! that settles after it.

use std::collections::HashMap;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandListResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ProviderCommandsSubscription;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::driver::session_control::ProviderCommandsListener;
use sidekicks_std::mutex_lock::lock;

use super::ClaudeSessionControls;
use crate::DESCRIPTOR;
use crate::session::errors::record_unheard_claude_failure;

// One follower of a session's command list.
struct ClaudeCommandFollower {
    listener: ProviderCommandsListener,
    // Whether a list the live process declared went out to it, after which an answer at rest is
    // older than the list it holds.
    has_live_list: bool,
}

/// Each session's followers of its command list, by their own ids.
#[derive(Default)]
pub(super) struct ClaudeCommandFollowers {
    by_session: HashMap<SessionId, HashMap<u64, ClaudeCommandFollower>>,
    next_follower: u64,
}

impl ClaudeSessionControls {
    /// Follows the session's command list: the listener gets the list the session's live process
    /// declared now, else, with no live process or none declared yet, the list read at rest on
    /// `provider_account_id`'s account, or the provider's current one with none, once it answers;
    /// then each list the process declares, until the subscription drops. A session process coming
    /// up or going down is waited out before any read at rest, which starts no session process and
    /// keeps none awake; one that fails is recorded and sends nothing.
    pub(crate) fn subscribe_provider_commands(
        self: &Arc<Self>,
        session_id: SessionId,
        provider_account_id: Option<ProviderAccountId>,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription {
        let first = Arc::clone(&listener);
        let follower = self.lock().followers.add(session_id, listener);
        match (self.read_commands)(session_id) {
            Some(current) => first(current),
            None => self.send_first_list(session_id, follower, provider_account_id),
        }
        let tables = Arc::clone(&self.tables);
        ProviderCommandsSubscription::new(move || {
            lock(&tables).followers.remove(session_id, follower);
        })
    }

    /// Gives every follower of the session the list its live process now declares, each marked
    /// under the tables' lock as holding a live list before it is sent.
    pub(super) fn send_live_list(&self, session_id: SessionId) {
        // Read only for a session someone follows, since each read checks every entry again.
        if !self.lock().followers.by_session.contains_key(&session_id) {
            return;
        }
        let Some(current) = (self.read_commands)(session_id) else {
            return;
        };
        let listeners = self.lock().followers.mark_live_list(session_id);
        for listener in &listeners {
            listener(current.clone());
        }
    }

    // On a task of its own, waits out a session process coming up or going down, then sends
    // `follower` the list that process holds, else the list read at rest once it answers, or the
    // live list instead where the session turned live meanwhile; the check that no live list went
    // out to the follower and the send are one step under the tables' lock. A failed read is
    // recorded and the follower waits for the next list.
    fn send_first_list(
        self: &Arc<Self>,
        session_id: SessionId,
        follower: u64,
        provider_account_id: Option<ProviderAccountId>,
    ) {
        let controls = Arc::clone(self);
        drop(tokio::spawn(async move {
            // Only waits, and wakes no session, so no process at rest starts beside the session's
            // own while it comes up.
            let held = controls
                .run_start
                .slots
                .live_after_transitions(session_id)
                .await
                .and_then(|_live| (controls.read_commands)(session_id));
            let at_rest = if held.is_some() {
                None
            } else {
                // A follow that ended during the wait starts no process.
                if !controls.lock().followers.is_following(session_id, follower) {
                    return;
                }
                controls
                    .read_list_at_rest(session_id, provider_account_id)
                    .await
                    .inspect_err(|error| {
                        record_unheard_claude_failure(
                            DriverDiagnosticKind::ProcessReportFailed,
                            session_id,
                            "reading the command list at rest",
                            error,
                        );
                    })
                    .ok()
            };
            // Read again before the tables are locked, as every read of the live list is.
            let live = held.or_else(|| (controls.read_commands)(session_id));
            let Some(list) = live.or(at_rest) else {
                return;
            };
            controls
                .lock()
                .followers
                .send_at_rest(session_id, follower, list);
        }));
    }

    // The session's list read at rest on `provider_account_id`'s account, else the provider's
    // current one, as a live session's list is shaped: one group, with no run. Fails as the
    // current account cannot be read and as the read fails.
    async fn read_list_at_rest(
        &self,
        session_id: SessionId,
        provider_account_id: Option<ProviderAccountId>,
    ) -> Result<ProviderCommandListResponse, DriverError> {
        let reads = &self.resting_listings;
        let accounts = &reads.sources.ports.provider_accounts;
        let provider_account_id = match provider_account_id {
            Some(bound) => bound,
            None => read_current_account(accounts, DESCRIPTOR.provider_id()).await?,
        };
        let binding = ProviderCommandBinding {
            provider_name: DESCRIPTOR.provider_id(),
            provider_account_id,
        };
        let (group, _agents) = reads.read(session_id, binding, None, &[]).await?;
        Ok(ProviderCommandListResponse {
            bindings: BoundedVec::new(vec![group]).expect("one group is within the bounds"),
        })
    }
}

impl ClaudeCommandFollowers {
    /// Forgets every follower of `session_id`.
    pub(super) fn forget_session(&mut self, session_id: SessionId) {
        self.by_session.remove(&session_id);
    }

    // Adds `listener` as a follower of `session_id` and answers its id.
    fn add(&mut self, session_id: SessionId, listener: ProviderCommandsListener) -> u64 {
        let follower = self.next_follower;
        self.next_follower += 1;
        let kept = ClaudeCommandFollower {
            listener,
            has_live_list: false,
        };
        self.by_session
            .entry(session_id)
            .or_default()
            .insert(follower, kept);
        follower
    }

    fn remove(&mut self, session_id: SessionId, follower: u64) {
        if let Some(followers) = self.by_session.get_mut(&session_id) {
            followers.remove(&follower);
            if followers.is_empty() {
                self.by_session.remove(&session_id);
            }
        }
    }

    // Marks every follower of `session_id` as holding a live list and answers their listeners.
    fn mark_live_list(&mut self, session_id: SessionId) -> Vec<ProviderCommandsListener> {
        self.by_session
            .get_mut(&session_id)
            .map_or_default(|followers| {
                followers
                    .values_mut()
                    .map(|follower| {
                        follower.has_live_list = true;
                        Arc::clone(&follower.listener)
                    })
                    .collect()
            })
    }

    // Whether `follower` still follows `session_id`.
    fn is_following(&self, session_id: SessionId, follower: u64) -> bool {
        self.by_session
            .get(&session_id)
            .is_some_and(|followers| followers.contains_key(&follower))
    }

    // Sends `list` to `follower` while it still follows and no live list went out to it.
    fn send_at_rest(
        &self,
        session_id: SessionId,
        follower: u64,
        list: ProviderCommandListResponse,
    ) {
        if let Some(kept) = self
            .by_session
            .get(&session_id)
            .and_then(|followers| followers.get(&follower))
            && !kept.has_live_list
        {
            (kept.listener)(list);
        }
    }
}
