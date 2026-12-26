//! The follow of a session's command list: the list its live process declared, else the list read
//! at rest, then each list the process declares, a live list never replaced by an answer at rest
//! that settles after it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
    // Order only this listener's synchronous sends. It may drop its subscription while
    // receiving a list, so the registry lock must already have been released.
    sent: Mutex<Option<u64>>,
}

impl ClaudeCommandFollower {
    fn send(&self, order: u64, list: ProviderCommandListResponse) {
        let mut sent = lock(&self.sent);
        if sent.is_none_or(|last| last < order) {
            *sent = Some(order);
            (self.listener)(list);
        }
    }
}

/// Each session's followers of its command list, by their own ids.
#[derive(Default)]
pub(super) struct ClaudeCommandFollowers {
    by_session: HashMap<SessionId, HashMap<u64, Arc<ClaudeCommandFollower>>>,
    next_follower: u64,
    next_list: u64,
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
        let first = Arc::new(ClaudeCommandFollower {
            listener,
            sent: Mutex::default(),
        });
        let follower = self.lock().followers.add(session_id, Arc::clone(&first));
        match self.live_list(session_id) {
            Some(current) => first.send(0, current),
            None => self.read_after_transition(session_id, vec![follower], 0, provider_account_id),
        }
        let tables = Arc::clone(&self.tables);
        ProviderCommandsSubscription::new(move || {
            lock(&tables).followers.remove(session_id, follower);
        })
    }

    /// Number each change before reading it, so a slow earlier read cannot overtake a
    /// newer process, reload or discovery push. The first read always has order zero.
    pub(crate) fn send_live_list(&self, session_id: SessionId) {
        let Some((order, listeners)) = self.lock().followers.next_change(session_id) else {
            return;
        };
        if let Some(current) = self.live_list(session_id) {
            self.notify(session_id, &listeners, order, current);
        }
    }

    fn live_list(&self, session_id: SessionId) -> Option<ProviderCommandListResponse> {
        let live = self.run_start.slots.live_session(session_id)?;
        let (account, admission) = live.account.admission()?;
        let run_id = self
            .run_start
            .routes
            .lead_run_on(session_id)
            .map(|lead| lead.run_id);
        let group = live.command_group(run_id, Some(&account)).ok()?;
        (self.run_start.is_live(&live) && admission.strong_count() > 0).then(|| {
            ProviderCommandListResponse {
                bindings: BoundedVec::new(vec![group]).expect("one group is within the bounds"),
            }
        })
    }

    /// A retained conversation can outlive the process that declared its last list.
    /// Never wait for a close on the task that close itself is joining.
    pub(crate) fn refresh_resting_list(
        self: &Arc<Self>,
        session_id: SessionId,
        account: ProviderAccountId,
    ) {
        if let Some((order, followers)) = self.lock().followers.next_change(session_id) {
            self.read_after_transition(session_id, followers, order, Some(account));
        }
    }

    // An absent slot after the transition or during the first read needs the
    // same account-bound short process. An adopted live declaration wins.
    fn read_after_transition(
        self: &Arc<Self>,
        session_id: SessionId,
        followers: Vec<u64>,
        order: u64,
        provider_account_id: Option<ProviderAccountId>,
    ) {
        let controls = Arc::clone(self);
        drop(tokio::spawn(async move {
            let slots = &controls.run_start.slots;
            drop(slots.live_after_transitions(session_id).await);
            if controls.run_start.restarts.is_stopped() {
                return;
            }
            if let Some(live) = controls.live_list(session_id) {
                if order == 0 {
                    controls.notify(session_id, &followers, order, live);
                }
                return;
            }
            if !controls
                .lock()
                .followers
                .by_session
                .get(&session_id)
                .is_some_and(|current| followers.iter().any(|id| current.contains_key(id)))
            {
                return;
            }
            let at_rest = controls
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
                .ok();
            drop(slots.live_after_transitions(session_id).await);
            if !controls.run_start.restarts.is_stopped()
                && let Some(list) = controls.live_list(session_id).or(at_rest)
            {
                controls.notify(session_id, &followers, order, list);
            }
        }));
    }

    fn notify(
        &self,
        session_id: SessionId,
        followers: &[u64],
        order: u64,
        list: ProviderCommandListResponse,
    ) {
        for id in followers {
            let listener = self
                .lock()
                .followers
                .by_session
                .get(&session_id)
                .and_then(|current| current.get(id))
                .cloned();
            if let Some(listener) = listener {
                listener.send(order, list.clone());
            }
        }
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
    fn next_change(&mut self, session_id: SessionId) -> Option<(u64, Vec<u64>)> {
        let listeners = self.by_session.get(&session_id)?;
        self.next_list += 1;
        Some((self.next_list, listeners.keys().copied().collect()))
    }

    /// Forgets every follower of `session_id`.
    pub(super) fn forget_session(&mut self, session_id: SessionId) {
        self.by_session.remove(&session_id);
    }

    // Adds `listener` as a follower of `session_id` and answers its id.
    fn add(&mut self, session_id: SessionId, listener: Arc<ClaudeCommandFollower>) -> u64 {
        let follower = self.next_follower;
        self.next_follower += 1;
        self.by_session
            .entry(session_id)
            .or_default()
            .insert(follower, listener);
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
}
