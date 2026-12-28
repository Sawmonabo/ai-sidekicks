//! The account's rate-limit readings one service keeps, each change taken on the connection's
//! reader in arrival order and counted, so a filing tells a newer reading from an older one, and a
//! queued failure retains its payer and reached type across any number of switches.
//! Complete reads keep Codex's own client's order: each is numbered as it is sent, its answer
//! dropped where a read sent after it was applied first; the pushes that arrive while it is out
//! are laid back over its answer, field by field per limit; and a hard-stop push or a switch drops
//! every read already sent. A switch also invalidates reads still waiting for the writer.

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::account::limits::applies_to_model;
use crate::app_server_protocol::{
    ACCOUNT_RATE_LIMITS_UPDATED_METHOD, ERROR_METHOD, HOOK_COMPLETED_METHOD, HOOK_STARTED_METHOD,
    THREAD_STATUS_CHANGED_METHOD, THREAD_TOKEN_USAGE_UPDATED_METHOD, TURN_COMPLETED_METHOD,
};
use crate::delivery::failure_cause::CODEX_USAGE_LIMIT_EXCEEDED_ERROR;
use crate::delivery::memory::read_codex_error_kind;
use crate::rate_limits::next_quota_order;
use crate::rate_limits::reading::{
    ordinary_allowed, ordinary_snapshot, valid_reply, valid_snapshot,
};
use crate::service::command::catalog::CatalogCredential;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexRequestAttempt;
use crate::service::supervisor::start::{
    LOADED_THREADS_PAGE_BOUND, LOADED_THREADS_PAGE_LIMIT, read_codex_loaded_threads,
};
use crate::thread::view::{CodexThreadStatus, read_thread_status_change};
use crate::token_usage::read_codex_token_usage;
use crate::transport::connection::CodexAnswerHook;
use crate::usage_limit_signal::{
    CodexRateLimitObservation, CodexReportedLimit, CodexUsageAtReceipt, is_codex_hard_stop,
    observe_codex_rate_limit_read, observe_codex_rate_limit_update,
};

struct LoadedThread {
    last_seen: u64,
    // True if this thread may still hold an earlier payer's allowance.
    ambiguous: bool,
}

/// Codex replays a loaded thread's last limits even on a later turn that
/// received no new limits. The notification names neither a thread nor a login.
#[derive(Default)]
pub(super) struct QuotaThreads {
    loaded: BTreeMap<String, LoadedThread>,
    // A retained process can have conversations we have not seen on this dial.
    unknown: bool,
    revision: u64,
    // Listings started before a login, close, overflow or accepted list are stale.
    oldest_listing: u64,
    // Coalesce close notifications while one listing is already on this dial.
    checking_dial: Option<u64>,
    check_requested: Option<u64>,
}

impl QuotaThreads {
    /// Remember a thread before it can report a cached token count.
    pub(super) fn loaded(&mut self, id: &str) {
        self.revision += 1;
        self.remember(id, self.unknown);
    }

    fn remember(&mut self, id: &str, ambiguous: bool) {
        if let Some(thread) = self.loaded.get_mut(id) {
            thread.last_seen = self.revision;
        } else if self.loaded.len()
            >= LOADED_THREADS_PAGE_BOUND * LOADED_THREADS_PAGE_LIMIT as usize
        {
            self.unknown = true;
            self.oldest_listing = self.revision;
        } else {
            self.loaded.insert(
                id.to_owned(),
                LoadedThread {
                    last_seen: self.revision,
                    ambiguous,
                },
            );
        }
    }

    fn invalidate_listings(&mut self) {
        self.revision += 1;
        self.oldest_listing = self.revision;
    }

    /// A retained process may have served another login before the daemon rejoined.
    pub(super) fn retained(&mut self) {
        self.unknown = true;
        self.change_payer();
    }

    fn change_payer(&mut self) {
        self.invalidate_listings();
        for thread in self.loaded.values_mut() {
            thread.ambiguous = true;
        }
    }

    /// Mark the start of a listing before requesting its first page.
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    /// Only a successful loaded-thread list proves an old cache left. A close can
    /// be stale, and a fresh allowance read never clears Codex's per-thread state.
    pub(super) fn listed(&mut self, revision: u64, ids: &[String]) {
        if revision < self.oldest_listing || revision > self.revision {
            return;
        }
        self.check_requested = None;
        self.invalidate_listings();
        // Keep each thread seen since the request, even if missing from the
        // reply. Its activity says nothing about another thread's absence.
        for id in ids {
            if let Some(thread) = self.loaded.get_mut(id) {
                thread.last_seen = self.revision;
            }
        }
        self.loaded.retain(|_, thread| thread.last_seen > revision);
        let unknown = mem::take(&mut self.unknown);
        for id in ids {
            self.remember(id, unknown);
        }
    }

    fn ambiguous(&self) -> bool {
        self.unknown || self.loaded.values().any(|thread| thread.ambiguous)
    }
}

/// The writer stamps a read at the first queue, without entering service routing.
/// The reader sees the stamp and its publication together, even on another worker.
#[derive(Default)]
pub(crate) struct ReadOrder(Mutex<Option<(u64, SystemTime)>>);

impl ReadOrder {
    /// Called exactly once by the transport while the writer owns the request.
    pub(crate) fn queued(&self) {
        let mut sent = lock(&self.0);
        *sent = Some((next_quota_order(), SystemTime::now()));
    }

    /// A read waiting for the writer cannot yet supersede or overlay a push.
    pub(crate) fn ticket(&self) -> Option<u64> {
        lock(&self.0).map(|(ticket, _)| ticket)
    }
}

struct PendingRead {
    order: Weak<ReadOrder>,
    pushed: CodexRateLimitObservation,
}

// Codex can also report usageLimitExceeded for a billing refusal. Only an
// explicit reached mark sent after this failed attempt can distinguish them.
struct FailedAttempt {
    attempt: CodexRequestAttempt,
    dial: u64,
    login: Arc<CatalogCredential>,
    model: Option<ProviderToken>,
    limit: Option<CodexReportedLimit>,
    saw_system_error: bool,
}

/// One account's readings across reconnects, until the next account or credential takes over.
#[derive(Default)]
pub(super) struct CodexRateLimitReadings {
    /// Native thread caches outlive individual turns and reads.
    pub(super) threads: QuotaThreads,
    failed: Option<FailedAttempt>,
    observation: CodexRateLimitObservation,
    // A browser login can replace the credential without changing the account id.
    credential: Option<Arc<CatalogCredential>>,
    // A local snapshot can include slots from several independently ordered pushes.
    pushed: BTreeMap<(String, bool), u64>,
    // The last arrival taken for filing. A later callback drains only newer slots.
    taken: u64,
    // Raised at each change, on the reader, so its order is the frames' order.
    arrival: u64,
    // Registration binds the payer before waiting. Only the writer determines send order.
    reads_out: Vec<PendingRead>,
    ordinary_allowed: Option<SystemTime>,
    // Only a surviving opted-in reply can authorize an automatic model change.
    applied: Option<u64>,
    // One receiver for all attached leads. Increment for a new payer or a usage failure.
    live: watch::Sender<u64>,
}

/// The readings as one filing takes them: the account they are read under, the readings, and
/// their place in the service's arrival order.
pub(crate) struct CodexRateLimitReading {
    /// The account the service ran on when the readings were taken.
    pub(crate) provider_account_id: Option<ProviderAccountId>,
    /// The login that supplied these readings, even if the service has since moved.
    pub(crate) credential: Option<Arc<CatalogCredential>>,
    /// The last complete request whose answer still owns the snapshot.
    pub(crate) applied: Option<u64>,
    /// Confirmed by Codex against the payer of the last complete reply.
    pub(crate) ordinary_allowed: Option<SystemTime>,
    /// The readings.
    pub(crate) observation: CodexRateLimitObservation,
    pushed: BTreeMap<(String, bool), u64>,
}

impl CodexRateLimitReading {
    /// An overlaid slot retains the push's own order, even when a read files it later.
    pub(crate) fn window_order(&self, id: &str, secondary: bool) -> u64 {
        self.pushed
            .get(&(id.to_owned(), secondary))
            .copied()
            .or(self.applied)
            .expect("a filed window belongs to an accepted read or a push")
    }
}

impl CodexRateLimitReadings {
    // Only a confirmed hand identifies the payer of an unthreaded frame. A second
    // service can already use another workspace under the same local account.
    fn select_login(
        &mut self,
        service: &CodexService,
        fixed: Option<Arc<CatalogCredential>>,
    ) -> Option<String> {
        let account = service.provider_account_id();
        let (selected, workspace) = match service.quota_login(fixed) {
            Some((login, workspace)) => (Some(login), workspace),
            None => (None, None),
        };
        let selected = selected.filter(|login| {
            account
                .as_ref()
                .is_some_and(|id| login.available(service, id))
        });
        let changed = match (&self.credential, &selected) {
            (Some(prior), Some(current)) => !Arc::ptr_eq(prior, current),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.clear();
            self.credential = selected;
        }
        workspace
    }

    /// Lay a push over each earlier queued read, or drop those reads on a hard stop.
    /// Return whether any slots should be compared with the shared account record.
    pub(super) fn merge_update(&mut self, service: &CodexService, update: &Value) -> bool {
        let failed = self.failed.take();
        let arrival = next_quota_order();
        if self.threads.ambiguous() {
            return false;
        }
        let fixed = service.catalog_credential();
        if !service.uses_handed_login()
            && service.home().provider_account_id().is_some()
            && fixed.as_ref().is_none_or(|login| !login.ready(service))
        {
            return false;
        }
        let workspace = self.select_login(service, fixed);
        if service.uses_handed_login()
            && (self.credential.is_none()
                || !crate::rate_limits::matches_workspace(update, workspace.as_deref()))
        {
            return false;
        }
        let valid = update.get("rateLimits").is_some_and(valid_snapshot);
        // Sparse markers can arrive with no numeric windows. Withdraw the prior
        // grant until a complete response can establish which scopes remain usable.
        if (!valid || !ordinary_snapshot(&update["rateLimits"], None, None))
            && let Some(login) = &self.credential
        {
            login.stop_ordinary_usage(arrival);
        }
        if !valid {
            return false;
        }
        let frame = observe_codex_rate_limit_update(CodexRateLimitObservation::default(), update);
        if let Some(mut failed) = failed
            && self
                .credential
                .as_ref()
                .is_some_and(|login| Arc::ptr_eq(login, &failed.login))
            && let Some(limit) = frame.reported_limit()
        {
            let applies = match &limit {
                CodexReportedLimit::Plan { limit_id, .. } => limit_id.as_ref().is_some_and(|id| {
                    let id = id.as_str();
                    let label = frame
                        .model_alias(id)
                        .or_else(|| self.observation.model_alias(id));
                    applies_to_model(
                        id,
                        label,
                        failed.model.as_ref().map_or("", ProviderToken::as_str),
                    ) == Some(true)
                }),
                CodexReportedLimit::Credits(_) => true,
            };
            if applies {
                failed.limit = Some(limit);
                self.failed = Some(failed);
            }
        }
        let stopped = is_codex_hard_stop(update);
        if stopped {
            self.applied = None;
        }
        self.reads_out.retain_mut(|read| {
            let Some(order) = read.order.upgrade() else {
                return false;
            };
            if order.ticket().is_none_or(|sent| sent > arrival) {
                return true;
            }
            if stopped {
                return false;
            }
            read.pushed = observe_codex_rate_limit_update(mem::take(&mut read.pushed), update);
            true
        });
        let merged = observe_codex_rate_limit_update(self.observation.clone(), update);
        if merged != self.observation {
            self.observation = merged;
            self.live.send_modify(|_| {});
        }
        // A different service may have retired a locally unchanged slot.
        self.arrival = arrival;
        let mut supplied = false;
        for (id, secondary, _) in frame.windows() {
            self.pushed.insert((id.to_owned(), secondary), arrival);
            supplied = true;
        }
        supplied
    }

    // A withdrawn transport slot drops the hook. Never take routing on that drop.
    fn reserve_read(&mut self) -> Arc<ReadOrder> {
        let order = Arc::new(ReadOrder::default());
        self.reads_out.retain(|read| read.order.strong_count() != 0);
        self.reads_out.push(PendingRead {
            order: Arc::downgrade(&order),
            pushed: CodexRateLimitObservation::default(),
        });
        order
    }

    // Only a successful answer still outstanding can supersede earlier queued reads.
    fn answer_read(&mut self, order: &Arc<ReadOrder>, reply: Option<&Value>) {
        let id = Arc::downgrade(order);
        let Some(index) = self
            .reads_out
            .iter()
            .position(|read| read.order.ptr_eq(&id))
        else {
            return;
        };
        let read = self.reads_out.swap_remove(index);
        let (Some(reply), Some(sent)) = (reply, order.ticket()) else {
            return;
        };
        let observation = valid_reply(reply).then(|| observe_codex_rate_limit_read(reply));
        let allowed = observation.is_some() && ordinary_allowed(reply, observation.as_ref());
        if !allowed && let Some(login) = &self.credential {
            login.stop_ordinary_usage(sent);
        }
        let Some(mut observation) = observation else {
            return;
        };
        self.ordinary_allowed = lock(&order.0).filter(|_| allowed).map(|(_, at)| at);
        self.reads_out.retain(|other| {
            other
                .order
                .upgrade()
                .is_some_and(|order| order.ticket().is_none_or(|other_sent| other_sent > sent))
        });
        observation.lay_pushes_over(&read.pushed);
        // Pending pushes older than the answer's request have been superseded.
        self.pushed.retain(|_, received| *received > sent);
        self.applied = Some(sent);
        self.replace(observation);
    }

    fn replace(&mut self, observation: CodexRateLimitObservation) {
        self.observation = observation;
        self.arrival = next_quota_order();
    }

    /// A different attempt starting before the final error makes both requests
    /// ambiguous. Codex serializes retries of one foreground request.
    pub(super) fn begin_attempt(&mut self, attempt: &CodexRequestAttempt) -> bool {
        self.threads.loaded(&attempt.thread_id);
        self.failed
            .take()
            .is_none_or(|failed| attempt.retries(&failed.attempt))
    }

    /// A competing attempt breaks the link to an unthreaded quota push.
    pub(super) fn forget_attempt(&mut self) {
        self.failed = None;
    }

    /// Keep at most one failed foreground attempt, bound to its original provider login.
    pub(super) fn failed_attempt(
        &mut self,
        service: &CodexService,
        dial: u64,
        attempt: &CodexRequestAttempt,
        model: Option<ProviderToken>,
    ) {
        self.failed = service.usage_credential().map(|login| FailedAttempt {
            attempt: attempt.clone(),
            dial,
            login,
            model,
            limit: None,
            saw_system_error: false,
        });
    }

    /// Codex sends a failed post-hook, optionally the turn's token count, the
    /// unthreaded limits push, then the final error. Drop interrupted sequences
    /// and never borrow a reached mark from a read or the service's cache.
    pub(super) fn usage_at_receipt(
        &mut self,
        service: &CodexService,
        dial: u64,
        method: &str,
        thread: Option<&str>,
        params: &RawValue,
    ) -> Option<Arc<CodexUsageAtReceipt>> {
        let mut failed = self.failed.take()?;
        if failed.dial != dial {
            return None;
        }
        let same_thread = thread == Some(failed.attempt.thread_id.as_str());
        if failed.limit.is_none() {
            let expected = match method {
                ACCOUNT_RATE_LIMITS_UPDATED_METHOD => thread.is_none(),
                HOOK_STARTED_METHOD | HOOK_COMPLETED_METHOD => same_thread,
                THREAD_TOKEN_USAGE_UPDATED_METHOD => {
                    same_thread
                        && read_codex_token_usage(params)?.named_turn_id.as_deref()
                            == Some(failed.attempt.turn_id.as_str())
                }
                _ => false,
            };
            if expected {
                self.failed = Some(failed);
            }
            return None;
        }
        // On an active thread Codex publishes the change to systemError
        // immediately before its final error. This status alone proves no limit.
        if same_thread
            && !failed.saw_system_error
            && method == THREAD_STATUS_CHANGED_METHOD
            && read_thread_status_change(params) == Some(CodexThreadStatus::SystemError)
        {
            failed.saw_system_error = true;
            self.failed = Some(failed);
            return None;
        }
        if !same_thread
            || !matches!(method, ERROR_METHOD | TURN_COMPLETED_METHOD)
            || !failed
                .attempt
                .final_error_matches(method, params, |error| {
                    read_codex_error_kind(error).as_deref()
                        == Some(CODEX_USAGE_LIMIT_EXCEEDED_ERROR)
                })?
        {
            return None;
        }
        let limit = failed.limit?;
        let payer = service.provider_account_id()?;
        let login = service.usage_credential()?;
        if !Arc::ptr_eq(&login, &failed.login) {
            return None;
        }
        login.available(service, &payer).then(|| {
            Arc::new(CodexUsageAtReceipt {
                payer,
                login,
                limit,
            })
        })
    }

    fn clear(&mut self) {
        self.forget_attempt();
        self.observation = CodexRateLimitObservation::default();
        self.ordinary_allowed = None;
        self.credential = None;
        self.applied = None;
        self.pushed.clear();
        self.reads_out.clear();
        self.arrival = next_quota_order();
    }

    // Drop every outstanding read on the old login. Its queued frames hold their own evidence.
    fn restart(&mut self) {
        self.clear();
        self.live.send_modify(|serial| *serial += 1);
    }

    fn snapshot(
        &self,
        provider_account_id: Option<ProviderAccountId>,
        supplied: Option<BTreeSet<(String, bool)>>,
    ) -> CodexRateLimitReading {
        CodexRateLimitReading {
            provider_account_id,
            credential: self.credential.clone(),
            applied: self.applied,
            ordinary_allowed: self.ordinary_allowed,
            observation: match supplied {
                Some(slots) => self.observation.selected_windows(slots),
                None => self.observation.clone(),
            },
            pushed: self.pushed.clone(),
        }
    }
}

impl CodexService {
    /// A thread may close before or after a payer change, or while disconnected.
    /// Only a current list proves its cached allowance can no longer be replayed.
    pub(super) fn check_quota_threads(self: &Arc<Self>, dial: u64, closed: Option<&str>) {
        if self.kind() != CodexServiceKind::Account {
            return;
        }
        let Ok(connection) = self.connection() else {
            return;
        };
        let mut routing = self.lock_routing();
        let threads = &mut routing.rate_limits.threads;
        if !self.is_routed_dial(dial)
            || !self.has_primary(&connection)
            || !threads.unknown
                && closed.map_or_else(
                    || threads.loaded.is_empty(),
                    |id| !threads.loaded.contains_key(id),
                )
        {
            return;
        }
        threads.invalidate_listings();
        let mut requested = threads.revision;
        threads.check_requested = Some(requested);
        if threads.checking_dial.replace(dial) == Some(dial) {
            return;
        }
        drop(routing);
        let service = Arc::clone(self);
        self.dependencies.tasks.spawn(async move {
            let mut retried = false;
            loop {
                let result = read_codex_loaded_threads(&connection, Some(&service)).await;
                if let Err(error) = &result {
                    tracing::debug!(
                        error = error as &(dyn std::error::Error + 'static),
                        "Codex did not confirm which threads still hold cached usage"
                    );
                }
                let mut routing = service.lock_routing();
                let threads = &mut routing.rate_limits.threads;
                if threads.checking_dial != Some(dial) {
                    return;
                }
                if let Some(latest) = threads.check_requested
                    && service.is_routed_dial(dial)
                    && service.has_primary(&connection)
                    && (latest != requested || result.is_ok() && !retried)
                {
                    // Another close deserves its own list. Retry a successful
                    // but invalidated list only once for the same close.
                    retried = latest == requested;
                    requested = latest;
                    continue;
                }
                threads.checking_dial = None;
                return;
            }
        });
    }

    /// The detached sign-in reserves this launch before the provider request. An old
    /// model request can still send a quota push on the primary connection afterwards.
    pub(crate) fn signing_in(&self, account: &ProviderAccountId) {
        let mut routing = self.lock_routing();
        self.dependencies.switching.admissions.signing_in(account);
        self.register_login();
        routing.rate_limits.clear();
        routing.rate_limits.threads.change_payer();
    }

    /// Start one cadence for this service, or wake its existing reader.
    pub(crate) fn watch_limits(&self, fresh_login: bool) -> Option<watch::Receiver<u64>> {
        let routing = self.lock_routing();
        let live = &routing.rate_limits.live;
        if live.receiver_count() == 0 {
            Some(live.subscribe())
        } else {
            live.send_modify(|serial| *serial += u64::from(fresh_login));
            None
        }
    }

    /// Retire the last lead's reader unless another lead arrived during the check.
    pub(crate) fn finish_limit_watch(
        &self,
        watch: watch::Receiver<u64>,
    ) -> Option<watch::Receiver<u64>> {
        let _routing = self.lock_routing();
        if watch.has_changed().unwrap_or(false) {
            return Some(watch);
        }
        drop(watch);
        None
    }

    /// Recompute cadence after a route change, or read immediately after a usage refusal.
    pub(crate) fn wake_limit_watch(&self, immediate: bool) {
        self.lock_routing()
            .rate_limits
            .live
            .send_modify(|serial| *serial += u64::from(immediate));
    }

    /// A full reply keeps its authority through sparse updates, until a stop or a newer read.
    pub(crate) fn live_limits(
        &self,
        ticket: u64,
        account: &ProviderAccountId,
    ) -> Option<CodexRateLimitObservation> {
        let routing = self.lock_routing();
        let readings = &routing.rate_limits;
        (readings.applied == Some(ticket)
            && self.provider_account_id().as_ref() == Some(account)
            && readings.credential.as_ref()?.available(self, account))
        .then(|| readings.observation.clone())
    }

    /// The original login's withdrawal token, only while this payer's ordinary usage merits
    /// a lower-credit offer. Never consult an account the service has already left.
    pub(crate) fn lower_credit_login(
        &self,
        account: &ProviderAccountId,
        selected_model: &str,
    ) -> Option<(Arc<CancellationToken>, Option<Sha256Hex>)> {
        let routing = self.lock_routing();
        let readings = &routing.rate_limits;
        let login = readings.credential.as_ref()?;
        (self.provider_account_id().as_ref() == Some(account)
            && login.available(self, account)
            && readings.observation.approaching_limit())
        .then(|| {
            (
                Arc::clone(&login.active),
                readings
                    .observation
                    .applicable_notice(selected_model)
                    .map(|notice| notice.occurrence.clone()),
            )
        })
    }

    /// The readings with the account they are read under and their arrival, taken together, so a
    /// switch landing between two reads never pairs one account with the other's readings.
    pub(crate) fn rate_limit_reading(&self) -> CodexRateLimitReading {
        let routing = self.lock_routing();
        routing
            .rate_limits
            .snapshot(self.provider_account_id(), None)
    }

    /// Drain only supplied push slots under the account filing lock. A read may use the
    /// entire observation only if its own answer still owns the snapshot.
    pub(crate) fn take_rate_limit_filing(
        &self,
        account: &ProviderAccountId,
        ticket: Option<u64>,
    ) -> Option<CodexRateLimitReading> {
        let mut routing = self.lock_routing();
        let readings = &mut routing.rate_limits;
        let payer = self.provider_account_id();
        if payer.as_ref() != Some(account) || ticket.is_some() && ticket != readings.applied {
            return None;
        }
        let supplied = if ticket.is_none() {
            let slots: BTreeSet<_> = readings
                .pushed
                .iter()
                .filter(|(_, order)| **order > readings.taken)
                .map(|(slot, _)| slot.clone())
                .collect();
            if slots.is_empty() {
                return None;
            }
            Some(slots)
        } else {
            None
        };
        readings.taken = readings.arrival;
        Some(readings.snapshot(payer, supplied))
    }

    /// Bind the current payer and return the writer's receipt and ordered answer hook.
    pub(crate) fn rate_limit_read_hook(
        &self,
        workspace: Option<String>,
    ) -> (Arc<ReadOrder>, CodexAnswerHook) {
        let (order, carried) = {
            let mut routing = self.lock_routing();
            let carried = routing
                .rate_limits
                .select_login(self, CatalogCredential::fixed(self));
            (routing.rate_limits.reserve_read(), carried)
        };
        let routing = Arc::clone(&self.routing);
        (
            Arc::clone(&order),
            Box::new(move |answer: Option<&RawValue>| {
                let reply =
                    answer.and_then(|reply| serde_json::from_str::<Value>(reply.get()).ok());
                let reply = reply.as_ref().filter(|value| {
                    let matches =
                        crate::rate_limits::matches_workspace(value, workspace.as_deref())
                            && crate::rate_limits::matches_workspace(value, carried.as_deref());
                    if !matches {
                        // Invalidate the receipt before waking the caller. A mismatched
                        // reply cannot count as success or clear this login's backoff.
                        *lock(&order.0) = None;
                    }
                    matches
                });
                lock(&routing).rate_limits.answer_read(&order, reply);
            }),
        )
    }

    /// Change payer and clear the old readings together, in order with received frames.
    pub(crate) fn restart_rate_limits<T>(&self, carry: impl FnOnce() -> T) -> T {
        let mut routing = self.lock_routing();
        let previous = self.quota_login(self.catalog_credential());
        let result = carry();
        let current = self.quota_login(self.catalog_credential());
        if !previous
            .zip(current)
            .is_some_and(|((old, before), (new, after))| Arc::ptr_eq(&old, &new) && before == after)
        {
            routing.rate_limits.threads.change_payer();
            routing.rate_limits.restart();
        }
        result
    }

    /// Capture the original payer before awaiting the account-read gate.
    pub(crate) fn usage_credential(&self) -> Option<Arc<CatalogCredential>> {
        self.quota_login(self.catalog_credential())
            .map(|(login, _)| login)
    }

    // Fixed pushes and login changes use launch authority. An authenticated read
    // instead supplies its request's registration.
    fn quota_login(
        &self,
        fixed: Option<Arc<CatalogCredential>>,
    ) -> Option<(Arc<CatalogCredential>, Option<String>)> {
        if self.uses_handed_login() {
            self.dependencies
                .switching
                .quota_login(&self.provider_account_id()?)
        } else {
            Some((fixed?, None))
        }
    }

    /// Replaces the readings with `observation`, as a complete read's answer does.
    #[cfg(test)]
    pub(crate) fn store_rate_limit_read(&self, observation: CodexRateLimitObservation) {
        self.lock_routing().rate_limits.replace(observation);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::CodexRateLimitReadings;

    // A whole set of the `codex` limit whose five-hour window stands at `used`.
    fn whole_set(used: u32) -> Value {
        json!({"rateLimits": {
            "limitId": "codex",
            "primary": {"usedPercent": used, "windowDurationMins": 300},
        }})
    }

    // Fails when a switch keeps the reads sent on the account it left: Codex does not promise to
    // answer requests in the order they were sent, so one answered after the switch's login would
    // replace the new account's readings with the old one's, and its new arrival would be filed
    // under the new account.
    #[test]
    fn a_read_sent_before_a_switch_and_answered_after_it_changes_nothing() {
        let mut readings = CodexRateLimitReadings::default();

        let sent_before = readings.reserve_read();
        sent_before.queued();
        readings.restart();
        let after_the_switch = (readings.observation.clone(), readings.arrival);
        readings.answer_read(&sent_before, Some(&whole_set(40)));

        assert_eq!(
            (readings.observation.clone(), readings.arrival),
            after_the_switch
        );
    }
}
