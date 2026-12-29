//! A login invalidates every model request in flight on a service. The request hooks bracket
//! each attempt, including retries and compaction, so time spent on tools need not delay a
//! login. A copy without hooks holds its lease for the whole turn.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::{
    ERROR_METHOD, THREAD_CLOSED_METHOD, THREAD_SETTINGS_UPDATED_METHOD, TURN_COMPLETED_METHOD,
    TURN_STARTED_METHOD,
};
use crate::config_read::OPENAI_PROVIDER_ID;
use crate::mcp::proxy::CodexProxy;
use crate::run::turn_interrupt::interrupt_codex_turn;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::CodexServiceRouting;
use crate::service::supervisor::runner::SERVICE_STOP_GRACE;
use crate::service::switching::hand_back::KeyRequest;
use crate::session::errors::CodexError;
use crate::session::history::CodexListedTurn;
use crate::session::owed_turn_ends::is_codex_turn_in_progress;
use crate::session::thread_turns::TurnFrame;
use crate::telemetry::sighting::RequestOutcome;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

/// The identity Codex sends on both sides of a model request attempt.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
pub(crate) struct CodexRequestAttempt {
    /// The conversation, checked against the tool call's metadata.
    pub(crate) thread_id: String,
    /// The turn whose final error can settle a foreground attempt.
    pub(in crate::service) turn_id: String,
    request_id: String,
    attempt_number: u32,
    kind: SamplingKind,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
enum SamplingKind {
    Sampling,
    ForegroundCompaction,
    BackgroundCompaction,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestError {
    turn_id: String,
    will_retry: bool,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Completion {
    turn: CompletedTurn,
}

#[derive(Deserialize)]
struct CompletedTurn {
    id: String,
    status: Option<String>,
    error: Option<Value>,
}

impl CodexRequestAttempt {
    /// Only a final error for this attempt's turn can settle it. An unrelated
    /// frame or a retry leaves the caller waiting for an outcome.
    pub(in crate::service) fn final_error_matches(
        &self,
        method: &str,
        params: &RawValue,
        matches: impl FnOnce(Option<&Value>) -> bool,
    ) -> Option<bool> {
        let error = match method {
            ERROR_METHOD => {
                let frame = read_codex_object::<RequestError>(params.get())?;
                if frame.turn_id != self.turn_id || frame.will_retry {
                    return None;
                }
                frame.error
            }
            TURN_COMPLETED_METHOD => {
                let turn = read_codex_object::<Completion>(params.get())?.turn;
                if turn.id != self.turn_id {
                    return None;
                }
                if turn.status.as_deref() != Some("failed") {
                    return Some(false);
                }
                turn.error
            }
            _ => return None,
        };
        Some(matches(error.as_ref()))
    }

    // Background compaction can overlap and outlive a turn. Its errors cannot be paired
    // with that turn's terminal status.
    fn has_turn_outcome(&self) -> bool {
        matches!(
            self.kind,
            SamplingKind::Sampling | SamplingKind::ForegroundCompaction
        ) && !self.request_id.trim().is_empty()
            && self.attempt_number > 0
    }

    /// Codex keeps the request id across retries, including a transport fallback.
    pub(in crate::service) fn retries(&self, previous: &Self) -> bool {
        self.thread_id == previous.thread_id
            && self.turn_id == previous.turn_id
            && self.request_id == previous.request_id
            && self.kind == previous.kind
            && self.attempt_number > previous.attempt_number
    }
}

// The loaded provider is a sibling of the thread. A fork's nested thread can still
// name the provider that wrote its history.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadLoad {
    thread: LoadedThread,
    model_provider: Option<Value>,
}

#[derive(Deserialize)]
struct LoadedThread {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsUpdate {
    thread_settings: ModelSettings,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelSettings {
    model_provider: Option<Value>,
}

// A dropped MCP call drops its future before its cancellation token can wake the waiter.
struct ParkedRequest<'a> {
    service: &'a CodexService,
    attempt: CodexRequestAttempt,
    owner: Arc<()>,
}

#[derive(Default)]
struct Admission {
    owner: Arc<()>,
    waiting: usize,
    active: bool,
    // A quota push is unthreaded. Overlapping attempts lose the right to claim it.
    sole_dial: Option<u64>,
    payer: Option<ProviderAccountId>,
}

impl Drop for ParkedRequest<'_> {
    fn drop(&mut self) {
        let turns = &mut self.service.lock_routing().running_turns;
        if let Some(admission) = turns.attempts.get_mut(&self.attempt)
            && Arc::ptr_eq(&admission.owner, &self.owner)
        {
            admission.waiting -= 1;
            if !admission.active && admission.waiting == 0 {
                turns.attempts.remove(&self.attempt);
            }
        }
    }
}

// The reservation that started this adoption and every turn seen since it
// began. A late background hook must not hide a parked foreground request.
struct AdoptingThread {
    owner: Arc<()>,
    observed: HashSet<String>,
}

/// The requests that may still use the current sign-in, kept under the routing lock.
#[derive(Default)]
pub(super) struct CodexRunningTurns {
    // Only the built-in OpenAI provider uses the service's handed key without auth overrides.
    provider_dials: HashMap<String, (u64, String)>,
    // A loaded conversation may have sent a request before the daemon reconnected.
    adopting: HashMap<String, AdoptingThread>,
    // A routed turn that has yet to reach a hook can already be running on adoption.
    unobserved: HashMap<String, String>,
    // A parked pre-hook can arrive before turn/started. Only admitted attempts delay login.
    attempts: HashMap<CodexRequestAttempt, Admission>,
    leased: usize,
    is_running: watch::Sender<bool>,
}

/// Tracks conversations whose turn start Codex need not replay on resume. Any newer hook
/// or turn frame takes precedence over the resume's snapshot.
pub(crate) struct CodexRequestAdoption<'a> {
    service: &'a CodexService,
    threads: &'a [String],
    owner: Arc<()>,
}

impl CodexService {
    /// A missed notification can hide a turn's completion. Reconcile only that turn, leaving
    /// later retries, background compaction and any surviving pre-hook intact.
    pub(crate) fn reconcile_turn(&self, thread: &str, turn: &CodexListedTurn) {
        let turns = &mut self.lock_routing().running_turns;
        if !is_codex_turn_in_progress(&turn.turn) {
            turns.completed(thread, &turn.id);
            turns.publish();
        }
    }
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
            if let Some(observation) = turns.adopting.get(thread_id)
                && Arc::ptr_eq(&observation.owner, &self.owner)
                && !observation.observed.contains(&turn.id)
            {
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
            if turns
                .adopting
                .get(thread)
                .is_some_and(|entry| Arc::ptr_eq(&entry.owner, &self.owner))
            {
                turns.adopting.remove(thread);
            }
        }
        turns.publish();
    }
}

/// A request that keeps its service's account unchanged until its reply is applied.
pub(crate) struct CodexTurnLease {
    routing: Weak<Mutex<CodexServiceRouting>>,
}

impl CodexRunningTurns {
    fn provider(
        &mut self,
        service: &CodexService,
        dial: u64,
        thread: &str,
        provider: Option<&Value>,
    ) {
        let id = provider.and_then(Value::as_str).filter(|id| !id.is_empty());
        let previous = match id {
            Some(id) => self
                .provider_dials
                .insert(thread.to_owned(), (dial, id.to_owned())),
            None => self.provider_dials.remove(thread),
        };
        if service.uses_handed_login()
            && id != Some(OPENAI_PROVIDER_ID)
            && previous.is_some_and(|(_, id)| id == OPENAI_PROVIDER_ID)
        {
            service
                .dependencies
                .switching
                .observe_key_request(service, KeyRequest::Lost(thread));
        }
    }

    fn model_provider(&self, service: &CodexService, thread: &str) -> Option<&str> {
        let (dial, provider) = self.provider_dials.get(thread)?;
        service.is_routed_dial(*dial).then_some(provider.as_str())
    }

    // Quota pushes lack a thread ID. Only a single foreground attempt on the
    // same dial can claim one. Loaded, idle conversations do not interfere.
    fn queue_attempt(
        &mut self,
        service: &CodexService,
        attempt: &CodexRequestAttempt,
        origin: Option<&CodexProxy>,
        uncontested: bool,
    ) -> Arc<()> {
        self.mark_observed(&attempt.thread_id, &attempt.turn_id);
        let sole_dial = if uncontested
            && self.attempts.is_empty()
            && self.unobserved.is_empty()
            && self.adopting.is_empty()
            && attempt.has_turn_outcome()
            && origin.is_some_and(CodexProxy::is_connected)
            && self.model_provider(service, &attempt.thread_id) == Some(OPENAI_PROVIDER_ID)
        {
            self.provider_dials
                .get(&attempt.thread_id)
                .map(|(dial, _)| *dial)
        } else {
            for other in self.attempts.values_mut() {
                other.sole_dial = None;
            }
            None
        };
        let admission = self.attempts.entry(attempt.clone()).or_default();
        admission.sole_dial = sole_dial;
        admission.waiting += 1;
        let owner = Arc::clone(&admission.owner);
        self.publish();
        owner
    }

    /// Keep first-request evidence ordered with the turn's admission, retries and release.
    pub(super) fn observe_key(
        &mut self,
        service: &CodexService,
        dial: u64,
        thread: &str,
        method: &str,
        params: &RawValue,
    ) {
        let event = match method {
            THREAD_SETTINGS_UPDATED_METHOD => {
                let settings = read_codex_object::<SettingsUpdate>(params.get());
                self.provider(
                    service,
                    dial,
                    thread,
                    settings
                        .as_ref()
                        .and_then(|update| update.thread_settings.model_provider.as_ref()),
                );
                return;
            }
            _ if !service.uses_handed_login() => return,
            THREAD_CLOSED_METHOD => KeyRequest::Lost(thread),
            ERROR_METHOD | TURN_COMPLETED_METHOD
                if self.model_provider(service, thread) == Some(OPENAI_PROVIDER_ID) =>
            {
                KeyRequest::Turn {
                    thread,
                    method,
                    params,
                }
            }
            _ => return,
        };
        service
            .dependencies
            .switching
            .observe_key_request(service, event);
    }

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
            self.completed(&thread_id, &turn_id);
        }
        self.publish();
    }

    fn mark_observed(&mut self, thread_id: &str, turn_id: &str) {
        if let Some(observed) = self.adopting.get_mut(thread_id) {
            observed.observed.insert(turn_id.to_owned());
        }
        if self
            .unobserved
            .get(thread_id)
            .is_some_and(|turn| turn == turn_id)
        {
            self.unobserved.remove(thread_id);
        }
    }

    fn completed(&mut self, thread_id: &str, turn_id: &str) {
        self.mark_observed(thread_id, turn_id);
        // Background compaction belongs to the session and can outlive its turn.
        self.attempts.retain(|attempt, _| {
            attempt.kind == SamplingKind::BackgroundCompaction
                || attempt.thread_id != thread_id
                || attempt.turn_id != turn_id
        });
    }

    /// Releases a conversation on unload and all routed conversations on process exit.
    pub(super) fn end(&mut self, thread_id: Option<&str>) {
        if let Some(thread_id) = thread_id {
            self.provider_dials.remove(thread_id);
            self.adopting.remove(thread_id);
            self.unobserved.remove(thread_id);
            self.attempts
                .retain(|attempt, _| attempt.thread_id != thread_id);
        } else {
            self.provider_dials.clear();
            self.adopting.clear();
            self.unobserved.clear();
            self.attempts.clear();
        }
        self.publish();
    }

    fn publish(&self) {
        let is_running = self.leased > 0
            || !self.adopting.is_empty()
            || !self.unobserved.is_empty()
            || self.attempts.values().any(|admission| admission.active);
        self.is_running.send_if_modified(|was_running| {
            let is_changed = *was_running != is_running;
            *was_running = is_running;
            is_changed
        });
    }
}

impl CodexService {
    /// The latest provider on the current dial, if the thread has named one.
    pub(crate) fn thread_model_provider(&self, thread: &str) -> Option<String> {
        self.lock_routing()
            .running_turns
            .model_provider(self, thread)
            .map(str::to_owned)
    }

    /// Read the loaded provider before locking routing because the reply can include history.
    pub(super) fn thread_loaded(&self, dial: u64, reply: &RawValue) {
        if let Some(load) = read_codex_object::<ThreadLoad>(reply.get()) {
            let mut routing = self.lock_routing();
            if self.is_routed_dial(dial) {
                routing.rate_limits.threads.loaded(&load.thread.id);
                routing.running_turns.provider(
                    self,
                    dial,
                    &load.thread.id,
                    load.model_provider.as_ref(),
                );
            }
        }
    }

    /// Keeps a login from cutting a request already running when the daemon reconnected.
    pub(crate) fn begin_request_adoption<'a>(
        &'a self,
        threads: &'a [String],
    ) -> CodexRequestAdoption<'a> {
        let turns = &mut self.lock_routing().running_turns;
        let owner = Arc::new(());
        for thread in threads {
            turns
                .adopting
                .entry(thread.clone())
                .or_insert_with(|| AdoptingThread {
                    owner: Arc::clone(&owner),
                    observed: HashSet::new(),
                });
        }
        turns.publish();
        CodexRequestAdoption {
            service: self,
            threads,
            owner,
        }
    }

    /// Keep this account through a request on this connection and its reply.
    /// Register before checking so no login can overtake a blocked write.
    /// Fails if the connection, its confirmed payer or its personal folder has changed.
    pub(crate) fn hold_payer(
        &self,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> Result<CodexTurnLease, CodexError> {
        let lease = self.hold_existing_payer(account, connection)?;
        self.check_personal_home()?;
        Ok(lease)
    }

    /// A steer on an admitted turn still belongs to its original connection during
    /// a settings handoff. Reject a displaced connection or payer.
    pub(crate) fn hold_existing_payer(
        &self,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
    ) -> Result<CodexTurnLease, CodexError> {
        let lease = self.lease_turn();
        if !self.serves_account_on(account, connection) {
            return Err(CodexError::Transport {
                detail: "The Codex account or connection changed.".to_owned(),
                cause: None,
            });
        }
        Ok(lease)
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
        origin: Option<&CodexProxy>,
        token: &CancellationToken,
    ) -> bool {
        if token.is_cancelled() {
            return false;
        }
        let launch = self.current_launch();
        let mut parked = ParkedRequest {
            service: self,
            attempt,
            owner: Arc::new(()),
        };
        let attempt = &parked.attempt;
        let switching = &self.dependencies.switching;
        let mut first = true;
        loop {
            let mut blocked_queue = None;
            // Count the attempt and check admission under the same lock a hand
            // uses to count outstanding answers. Never wait with that lock held.
            let held = {
                let mut routing = self.lock_routing();
                if first {
                    let uncontested = routing.rate_limits.begin_attempt(attempt);
                    parked.owner =
                        routing
                            .running_turns
                            .queue_attempt(self, attempt, origin, uncontested);
                    first = false;
                }
                // A failed binding write leaves only its own conversation parked. Its
                // helpers use the same queue, and a correcting login can still proceed.
                let held = switching.held_login().or_else(|| {
                    let session = self.session_of_thread(&attempt.thread_id)?;
                    let queue = routing.sender(&session, Some(&attempt.thread_id))?;
                    let held = queue.held_binding()?;
                    blocked_queue = Some(queue.clone());
                    Some(held)
                });
                let turns = &mut routing.running_turns;
                let Some(admission) = turns.attempts.get_mut(attempt) else {
                    return false;
                };
                if !Arc::ptr_eq(&admission.owner, &parked.owner) || token.is_cancelled() {
                    return false;
                }
                if admission.active {
                    return true;
                }
                if held.is_none() && switching.check_sign_in(self).is_ok() {
                    admission.active = true;
                    if matches!(self.home().kind, CodexHomeKind::Switching) && origin.is_some() {
                        admission.payer = switching.carried_account();
                    }
                    if attempt.has_turn_outcome()
                        && turns.model_provider(self, &attempt.thread_id)
                            == Some(OPENAI_PROVIDER_ID)
                        && origin.is_some_and(CodexProxy::is_connected)
                    {
                        switching.observe_key_request(self, KeyRequest::Started(attempt));
                    }
                    turns.publish();
                    return true;
                }
                held
            };
            let Some(mut held) = held else {
                if let Some(launch) = launch {
                    self.interrupt_unconfirmed_request(launch, attempt).await;
                }
                return false;
            };
            tokio::select! {
                biased;
                () = token.cancelled() => return false,
                () = async {
                    if let Some(queue) = &blocked_queue {
                        queue.closed().await;
                    }
                }, if blocked_queue.is_some() => return false,
                released = held.wait_for(|count| *count == 0) => {
                    if released.is_err() {
                        return false;
                    }
                }
            }
        }
    }

    // Codex sends a model request even after a failed pre-hook. First interrupt the
    // named turn. Background compaction can outlive that turn. If the interruption
    // cannot cover the attempt, stop only this daemon-owned account launch.
    async fn interrupt_unconfirmed_request(&self, launch: u64, attempt: &CodexRequestAttempt) {
        if self.current_launch() != Some(launch)
            || self.kind() != CodexServiceKind::Account
            || !(self.uses_handed_login()
                || matches!(self.home().kind, CodexHomeKind::ApiKeyAccount(_)))
        {
            return;
        }
        if attempt.kind != SamplingKind::BackgroundCompaction
            && let Ok(connection) = self.connection()
            && self.current_launch() == Some(launch)
            && let Ok(Ok(_)) = tokio::time::timeout(
                SERVICE_STOP_GRACE,
                interrupt_codex_turn(&connection, &attempt.thread_id, &attempt.turn_id),
            )
            .await
        {
            return;
        }
        let still_waiting = self
            .lock_routing()
            .running_turns
            .attempts
            .contains_key(attempt);
        if still_waiting
            && self.dependencies.switching.check_sign_in(self).is_err()
            && let Err(error) = self.stop_launch(launch).await
        {
            tracing::error!(
                error = &error as &(dyn std::error::Error + 'static),
                "Codex could not be stopped after losing its confirmed account"
            );
        }
    }

    /// Releases just the completed attempt, even if another try has already started.
    pub(crate) fn end_model_request(
        &self,
        attempt: &CodexRequestAttempt,
        origin: Option<&CodexProxy>,
        outcome: RequestOutcome,
    ) {
        let mut routing = self.lock_routing();
        let CodexServiceRouting {
            running_turns: turns,
            rate_limits,
            ..
        } = &mut *routing;
        rate_limits.forget_attempt();
        turns.mark_observed(&attempt.thread_id, &attempt.turn_id);
        if let Some(admission) = turns.attempts.remove(attempt)
            && admission.active
        {
            if origin.is_some_and(CodexProxy::is_connected) {
                if let Some(dial) = admission.sole_dial
                    && self.is_routed_dial(dial)
                    && outcome.status.as_deref() == Some("failed")
                    && turns.attempts.is_empty()
                    && turns.unobserved.is_empty()
                    && turns.adopting.is_empty()
                    && turns.leased == 0
                    && turns.model_provider(self, &attempt.thread_id) == Some(OPENAI_PROVIDER_ID)
                {
                    rate_limits.failed_attempt(self, dial, attempt, outcome.model.clone());
                }
                self.dependencies.switching.observe_key_request(
                    self,
                    KeyRequest::Finished(attempt, outcome.status.as_deref()),
                );
            }
            // Codex can wait for tools before sending the token count. Remember its
            // payer before waking the login, without extending the hold to those tools.
            if let Some(account) = admission.payer
                && origin.is_some()
            {
                self.request_payers
                    .record(&attempt.thread_id, &attempt.turn_id, account, outcome);
            }
        }
        turns.publish();
    }

    /// Start a change only while idle, under the same routing lock used by new leases.
    pub(in crate::service) fn when_idle<T>(&self, begin: impl FnOnce() -> T) -> Option<T> {
        let routing = self.lock_routing();
        let busy = *routing.running_turns.is_running.borrow();
        (!busy).then(begin)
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
