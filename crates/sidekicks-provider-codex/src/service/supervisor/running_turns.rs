//! A login invalidates every model request in flight on a service. The request hooks bracket
//! each attempt, including retries and compaction, so time spent on tools need not delay a
//! login. A copy without hooks holds its lease for the whole turn.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::{TURN_COMPLETED_METHOD, TURN_STARTED_METHOD};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::CodexServiceRouting;
use crate::session::history::CodexListedTurn;
use crate::session::owed_turn_ends::is_codex_turn_in_progress;
use crate::session::thread_turns::TurnFrame;
use crate::transport::connection::read_codex_object;

/// The identity Codex sends on both sides of a model request attempt.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
pub(crate) struct CodexRequestAttempt {
    /// The conversation, checked against the tool call's metadata.
    pub(crate) thread_id: String,
    turn_id: String,
    request_id: String,
    attempt_number: u32,
    kind: SamplingKind,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
enum SamplingKind {
    #[serde(rename = "background_compaction")]
    BackgroundCompaction,
    #[serde(other)]
    Foreground,
}

// A dropped MCP call drops its future before its cancellation token can wake the waiter.
struct ParkedRequest<'a> {
    service: &'a CodexService,
    attempt: CodexRequestAttempt,
}

impl Drop for ParkedRequest<'_> {
    fn drop(&mut self) {
        let turns = &mut self.service.lock_routing().running_turns;
        if turns.attempts.get(&self.attempt) == Some(&false) {
            turns.attempts.remove(&self.attempt);
        }
    }
}

/// The requests that may still use the current sign-in, kept under the routing lock.
#[derive(Default)]
pub(super) struct CodexRunningTurns {
    // A loaded conversation may have sent a request before the daemon reconnected.
    adopting: HashSet<String>,
    // A routed turn that has yet to reach a hook can already be running on adoption.
    unobserved: HashMap<String, String>,
    // A parked pre-hook can arrive before turn/started. Only admitted attempts delay login.
    attempts: HashMap<CodexRequestAttempt, bool>,
    leased: usize,
    is_running: watch::Sender<bool>,
}

/// Tracks conversations whose turn start Codex need not replay on resume. Any newer hook
/// or turn frame takes precedence over the resume's snapshot.
pub(crate) struct CodexRequestAdoption<'a> {
    service: &'a CodexService,
    threads: &'a [String],
}

impl CodexRequestAdoption<'_> {
    /// Counts a running turn until the first request boundary, excluding a wait for a
    /// person or another agent.
    pub(crate) fn resumed(&self, thread_id: &str, newest: Option<&CodexListedTurn>, is_held: bool) {
        if !is_held
            && let Some(turn) = newest
            && is_codex_turn_in_progress(&turn.turn)
        {
            let turns = &mut self.service.lock_routing().running_turns;
            if turns.adopting.remove(thread_id) {
                turns
                    .unobserved
                    .insert(thread_id.to_owned(), turn.id.clone());
            }
        }
    }
}

impl Drop for CodexRequestAdoption<'_> {
    fn drop(&mut self) {
        let turns = &mut self.service.lock_routing().running_turns;
        for thread in self.threads {
            turns.adopting.remove(thread);
        }
        turns.publish();
    }
}

/// A copy's turn counted among its service's running turns until dropped.
pub(crate) struct CodexTurnLease {
    routing: Weak<Mutex<CodexServiceRouting>>,
}

impl CodexRunningTurns {
    /// Reads a frame of the routed connection: a turn's start or end on any of its conversations.
    pub(super) fn observe(&mut self, method: &str, params: &RawValue) {
        let is_start = match method {
            TURN_STARTED_METHOD => true,
            TURN_COMPLETED_METHOD => false,
            _ => return,
        };
        let Some(frame) = read_codex_object::<TurnFrame>(params.get()) else {
            return;
        };
        let turn_id = frame
            .turn
            .and_then(|turn| turn.id)
            .filter(|id| !id.is_empty());
        let (Some(thread_id), Some(turn_id)) = (frame.thread_id, turn_id) else {
            return;
        };
        if is_start {
            self.adopting.remove(&thread_id);
            if !self
                .attempts
                .keys()
                .any(|attempt| attempt.thread_id == thread_id && attempt.turn_id == turn_id)
            {
                self.unobserved.insert(thread_id, turn_id);
            }
        } else {
            self.mark_observed(&thread_id, &turn_id);
            // Background compaction belongs to the session and can outlive its turn.
            self.attempts.retain(|attempt, _| {
                attempt.kind == SamplingKind::BackgroundCompaction
                    || attempt.thread_id != thread_id
                    || attempt.turn_id != turn_id
            });
        }
        self.publish();
    }

    fn mark_observed(&mut self, thread_id: &str, turn_id: &str) {
        self.adopting.remove(thread_id);
        if self
            .unobserved
            .get(thread_id)
            .is_some_and(|turn| turn == turn_id)
        {
            self.unobserved.remove(thread_id);
        }
    }

    /// Releases a conversation on unload and all routed conversations on disconnect.
    pub(super) fn end(&mut self, thread_id: Option<&str>) {
        match thread_id {
            Some(thread_id) => {
                self.adopting.remove(thread_id);
                self.unobserved.remove(thread_id);
                self.attempts
                    .retain(|attempt, _| attempt.thread_id != thread_id);
            }
            None => {
                self.adopting.clear();
                self.unobserved.clear();
                self.attempts.clear();
            }
        }
        self.publish();
    }

    fn publish(&self) {
        let is_running = self.leased > 0
            || !self.adopting.is_empty()
            || !self.unobserved.is_empty()
            || self.attempts.values().any(|active| *active);
        self.is_running.send_if_modified(|was_running| {
            let is_changed = *was_running != is_running;
            *was_running = is_running;
            is_changed
        });
    }
}

impl CodexService {
    /// Keeps a login from cutting a request already running when the daemon reconnected.
    pub(crate) fn begin_request_adoption<'a>(
        &'a self,
        threads: &'a [String],
    ) -> CodexRequestAdoption<'a> {
        let turns = &mut self.lock_routing().running_turns;
        turns.adopting.extend(threads.iter().cloned());
        turns.publish();
        CodexRequestAdoption {
            service: self,
            threads,
        }
    }

    /// Counts a copy's turn among the service's running turns until the lease is dropped.
    pub(crate) fn lease_turn(&self) -> CodexTurnLease {
        let turns = &mut self.lock_routing().running_turns;
        turns.leased += 1;
        turns.publish();
        CodexTurnLease {
            routing: Arc::downgrade(&self.routing),
        }
    }

    /// Admits the attempt on the current account or waits for a held login. A canceled
    /// pre-hook returns false without admitting its request.
    pub(crate) async fn begin_model_request(
        &self,
        attempt: CodexRequestAttempt,
        token: &CancellationToken,
    ) -> bool {
        if token.is_cancelled() {
            return false;
        }
        let mut held = {
            // Check the hold under the same lock the login takes to count outstanding answers.
            let turns = &mut self.lock_routing().running_turns;
            turns.mark_observed(&attempt.thread_id, &attempt.turn_id);
            let Some(held) = self.dependencies.switching.held_switch_on(self) else {
                turns.attempts.insert(attempt, true);
                turns.publish();
                return true;
            };
            turns.attempts.entry(attempt.clone()).or_insert(false);
            turns.publish();
            held
        };
        let parked = ParkedRequest {
            service: self,
            attempt,
        };
        loop {
            tokio::select! {
                _ = token.cancelled() => return false,
                _ = held.wait_for(|held| !*held) => {}
            }
            let turns = &mut self.lock_routing().running_turns;
            let Some(active) = turns.attempts.get_mut(&parked.attempt) else {
                // The turn ended, the thread unloaded or the connection closed while waiting.
                return false;
            };
            if let Some(next) = self.dependencies.switching.held_switch_on(self) {
                held = next;
            } else {
                *active = true;
                turns.publish();
                return true;
            }
        }
    }

    /// Releases just the completed attempt, even if another try has already started.
    pub(crate) fn end_model_request(&self, attempt: &CodexRequestAttempt) {
        let turns = &mut self.lock_routing().running_turns;
        turns.mark_observed(&attempt.thread_id, &attempt.turn_id);
        turns.attempts.remove(attempt);
        turns.publish();
    }

    /// Whether changing sign-in could interrupt a model request on this service.
    pub(crate) fn has_model_request(&self) -> bool {
        *self.lock_routing().running_turns.is_running.borrow()
    }

    /// Waits until the current account has no more answers in flight.
    pub(crate) async fn wait_for_no_model_requests(&self) {
        let mut is_running = self.lock_routing().running_turns.is_running.subscribe();
        // The sender lives with the service's routing, which outlives this wait.
        drop(is_running.wait_for(|is_running| !*is_running).await);
    }
}

impl Drop for CodexTurnLease {
    fn drop(&mut self) {
        if let Some(routing) = self.routing.upgrade() {
            let turns = &mut lock(&routing).running_turns;
            turns.leased -= 1;
            turns.publish();
        }
    }
}
