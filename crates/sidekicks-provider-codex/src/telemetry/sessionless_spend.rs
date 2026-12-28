//! One launch's charge survives its service, session and queue. A known session
//! uses the same batched usage and pricing path as its stream. Only responses
//! without a session go to the account's own ledger. Each write runs on the
//! export tasks, which shutdown waits for after the sessions.

use std::collections::VecDeque;
use std::error::Error;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::driver::ports::{
    RequestHeldListener, SessionlessOutcome, SessionlessRequest,
};
use sidekicks_provider::port::usage_sink::UsageSink;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_provider::usage_delta_accountant::compose_one_turn_spend;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::pricing::{
    BatchPlans, CodexBilling, CodexRecorderPricing, CodexRegion, compose_billing_turn,
    unknown_host_region,
};
use crate::service::supervisor::CodexAccountTimeline;
use crate::telemetry::completed_response::CodexCompletedResponse;
use crate::telemetry::copy_threads::{CodexCopyThreads, WindowReading};
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::placement::join::CodexJoinTargets;
use crate::telemetry::placement::{KEPT_RESPONSES, refuse_response};
use crate::telemetry::rollouts::fallback::{AnonymousOrigin, CodexLaunchRollouts};
use crate::telemetry::turn_costs::TurnCosts;
use crate::thread::ancestry::CodexInternalThread;

// The word a row carries for the region its request was processed in.
type CodexRegionWord = BoundedText<1, EVENT_FIELD_MAX_LEN>;

// A retry keeps the sign-in of the original launch.
struct CodexSessionlessCharge {
    request: SessionlessRequest,
    response: CodexCompletedResponse,
}

/// The driver's charge of the responses no session takes, shared by every launch and session.
pub(crate) struct CodexSessionlessSpend {
    request_held: Arc<PortRegistration<Arc<dyn RequestHeldListener>>>,
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    turn_costs: Arc<OnceLock<TurnCosts>>,
    live: Arc<LivePricing>,
    tasks: TaskTracker,
    // The charges a write refused or no repricing took yet, oldest first.
    waiting: Mutex<VecDeque<CodexSessionlessCharge>>,
}

/// What one launch charges outside any session with: the driver's charge, the region of the
/// launch's service, read once at its first export, and the accounts its service ran on, which
/// each response's account is read from by its time, the service gone or not.
#[derive(Clone)]
pub(crate) struct CodexLaunchCharge {
    spend: Arc<CodexSessionlessSpend>,
    launch: Arc<CodexLaunchRegionAndAccounts>,
}

// A launch's region, unset until read, and its service's account timeline.
struct CodexLaunchRegionAndAccounts {
    region: OnceLock<Option<CodexRegionWord>>,
    accounts: CodexAccountTimeline,
    joins: Mutex<CodexJoinTargets>,
    copies: Mutex<CodexCopyThreads>,
    rollouts: CodexLaunchRollouts,
}

impl CodexLaunchCharge {
    /// A launch's charge through `spend` for a service that runs on `accounts`, its region not
    /// read yet.
    pub(crate) fn new(
        spend: &Arc<CodexSessionlessSpend>,
        accounts: CodexAccountTimeline,
        rollouts: CodexLaunchRollouts,
    ) -> Self {
        Self {
            spend: Arc::clone(spend),
            launch: Arc::new(CodexLaunchRegionAndAccounts {
                region: OnceLock::new(),
                joins: Mutex::default(),
                copies: Mutex::default(),
                rollouts,
                accounts,
            }),
        }
    }

    /// Whether the launch's region was read.
    pub(crate) fn is_region_read(&self) -> bool {
        self.launch.region.get().is_some()
    }

    /// Keeps `region`, the launch's service's region as read; a region read already stays.
    pub(crate) fn keep_region(&self, region: Option<CodexRegionWord>) {
        self.launch.region.get_or_init(|| region);
    }

    /// The account the launch's service ran on at `at_ms`, in Unix milliseconds.
    pub(crate) fn account_at(&self, at_ms: u64) -> Option<ProviderAccountId> {
        self.launch.accounts.account_at(at_ms)
    }

    /// A fixed launch can authenticate a turn's sole payer even after the service has ended.
    pub(super) fn accounts(&self) -> &CodexAccountTimeline {
        &self.launch.accounts
    }

    pub(super) fn rollouts(&self) -> &CodexLaunchRollouts {
        &self.launch.rollouts
    }

    pub(super) fn copies(&self) -> std::sync::MutexGuard<'_, CodexCopyThreads> {
        lock(&self.launch.copies)
    }

    pub(super) fn joins(&self) -> std::sync::MutexGuard<'_, CodexJoinTargets> {
        lock(&self.launch.joins)
    }

    /// Recover an exact turn before routing. The account of an ordinary response
    /// stays the one at the time of the request, even on a split-payer turn.
    pub(super) fn place(&self, session: SessionId, exported: &mut CodexExportedResponse) {
        if exported.placed.is_some() {
            return;
        }
        let response = &exported.response;
        let joins = self.joins();
        let turn = match &response.turn_id {
            Some(id) => joins.exact(&response.conversation_id, id),
            None => joins.at(&response.conversation_id, response.observed_at_ms),
        };
        if let Some(turn) = turn.filter(|turn| turn.session_id == session) {
            exported.placed = Some(CodexOffStreamPlacement::OnTurn {
                turn_id: turn.turn_id.clone(),
                binding_id: turn.binding_id.clone(),
                is_fileless: false,
            });
        } else if joins
            .turns()
            .any(|turn| turn.thread_id == response.conversation_id && turn.session_id == session)
        {
            // No turn covers the reading. A later turn must not take it.
            exported.placed = Some(CodexOffStreamPlacement::Released);
        }
    }

    /// A full queue, shutdown or teardown may bypass the drain. Resolve the original
    /// launch first, without consulting another service that now holds the session.
    pub(crate) fn charge(&self, responses: Vec<CodexCompletedResponse>) {
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        for mut response in responses {
            let copies = self.copies();
            if let Some(copy) = copies.copy_of(&response.conversation_id) {
                response
                    .provider_account_id
                    .get_or_insert(copy.filing.provider_account_id);
                known.push((
                    copy.filing.session_id,
                    CodexExportedResponse {
                        response,
                        placed: Some(CodexOffStreamPlacement::Released),
                        rollout: None,
                    },
                ));
                continue;
            }
            drop(copies);
            let source = self.joins().source(&response.conversation_id);
            if let Some(worker) = source {
                self.charge_fileless(vec![response], Some(worker));
                continue;
            }
            if self
                .rollouts()
                .defer(self, &response, AnonymousOrigin::Shared)
            {
                continue;
            }
            let session = self.joins().session(&response.conversation_id);
            let Some(session) = session else {
                if !self
                    .rollouts()
                    .defer(self, &response, AnonymousOrigin::Hidden)
                {
                    unknown.push(response);
                }
                continue;
            };
            let mut exported = CodexExportedResponse {
                response,
                placed: None,
                rollout: None,
            };
            self.place(session, &mut exported);
            known.push((session, exported));
        }
        self.file(known);
        if !unknown.is_empty() {
            self.spend
                .charge(unknown, self.region(), self.accounts(), true);
        }
    }

    /// A private window pays for each request at the model and tier on its receipt.
    /// Even a named response must not also acquire a whole-turn charge.
    pub(super) fn charge_window(&self, readings: impl IntoIterator<Item = WindowReading>) {
        let charges = readings
            .into_iter()
            .map(|reading| {
                let response = reading.response;
                let request = SessionlessRequest {
                    provider: DESCRIPTOR.provider_id(),
                    provider_account_id: response
                        .provider_account_id
                        .clone()
                        .expect("the window registered its payer before dispatch"),
                    credential_generation: Some(reading.generation),
                    occurred_at: reading
                        .sent_at
                        .unwrap_or_else(|| observed_instant(response.observed_at_ms)),
                    spend: response.window_spend(),
                    billing_turn: None,
                    billing_uses_plan: None,
                    total_tokens: None,
                    sighting: None,
                };
                CodexSessionlessCharge { request, response }
            })
            .collect();
        self.spend.submit(charges);
    }

    /// Only evidence from the original launch can identify an unnamed worker.
    pub(crate) fn charge_fileless(
        &self,
        responses: Vec<CodexCompletedResponse>,
        worker: Option<CodexInternalThread>,
    ) {
        let origin = match worker {
            Some(CodexInternalThread::Memory) => return self.charge_worker(responses),
            Some(CodexInternalThread::Guardian(Some(parent))) => AnonymousOrigin::Reviewer(parent),
            _ => AnonymousOrigin::Hidden,
        };
        let unmatched = responses
            .into_iter()
            .filter(|response| !self.rollouts().defer(self, response, origin.clone()))
            .collect();
        self.charge_worker(unmatched);
    }

    /// Memory or another worker with no billing turn contributes only to lifetime spend.
    pub(crate) fn charge_worker(&self, responses: Vec<CodexCompletedResponse>) {
        if !responses.is_empty() {
            self.spend
                .charge(responses, self.region(), self.accounts(), false);
        }
    }

    /// The queue is closed. The handover still belongs to this session.
    pub(crate) fn charge_exported(&self, session: SessionId, exported: Vec<CodexExportedResponse>) {
        self.file(exported.into_iter().map(|row| (session, row)).collect());
    }

    fn region(&self) -> Option<&CodexRegionWord> {
        // A confirmed absence differs from a launch whose region has not been read.
        static UNKNOWN: LazyLock<Option<CodexRegionWord>> = LazyLock::new(unknown_host_region);
        match self.launch.region.get() {
            Some(region) => region.as_ref(),
            None => UNKNOWN.as_ref(),
        }
    }

    pub(super) fn file(&self, rows: Vec<(SessionId, CodexExportedResponse)>) {
        if rows.is_empty() {
            return;
        }
        let original = self.clone();
        self.spend.tasks.spawn(async move {
            original.record(rows).await;
        });
    }

    /// Await the durable filing before releasing ambiguous exports to the
    /// account ledger. The first sighting determines where the spend lands.
    pub(super) async fn record(&self, rows: Vec<(SessionId, CodexExportedResponse)>) {
        let Some(sink) = self.spend.usage.port() else {
            for (_, exported) in rows {
                refuse_response(
                    &exported.response,
                    "the session usage record is unavailable",
                );
            }
            return;
        };
        let mut batch = Vec::with_capacity(rows.len());
        for (session, exported) in rows {
            if let Some(metered) = exported.retained(session) {
                batch.push(metered);
            } else {
                refuse_response(&exported.response, "the launch cannot prove its payer");
            }
        }
        let billing = CodexBilling {
            accounts: self.accounts(),
            turns: self.spend.turn_costs.get(),
            region: CodexRegion::Known(self.region().cloned()),
        };
        let mut pricing = CodexRecorderPricing::new(Arc::clone(&self.spend.live));
        pricing
            .record_at(&**sink, batch, None, billing, &|error| {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "could not file a late Codex reading"
                );
            })
            .await;
    }
}

impl CodexSessionlessSpend {
    /// A charge that hands its requests to the repricing `request_held` registers, each write on a
    /// task of `tasks`, reading the sign-in kind of a search's account through `live`.
    pub(crate) fn new(
        request_held: Arc<PortRegistration<Arc<dyn RequestHeldListener>>>,
        usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
        live: Arc<LivePricing>,
        tasks: TaskTracker,
        turn_costs: Arc<OnceLock<TurnCosts>>,
    ) -> Self {
        Self {
            request_held,
            usage,
            live,
            turn_costs,
            tasks,
            waiting: Mutex::default(),
        }
    }

    /// The tasks each write runs on, which a test hands the driver's stop to wait for.
    #[cfg(test)]
    pub(crate) fn tasks(&self) -> &TaskTracker {
        &self.tasks
    }

    /// The repricing's intake each write hands its requests to, which a test registers its own on.
    #[cfg(test)]
    pub(crate) fn request_held(&self) -> &PortRegistration<Arc<dyn RequestHeldListener>> {
        &self.request_held
    }

    // Sessionless responses are exports. Rollout searches always have a session.
    fn charge(
        self: &Arc<Self>,
        responses: Vec<CodexCompletedResponse>,
        processing_region: Option<&CodexRegionWord>,
        accounts: &CodexAccountTimeline,
        can_identify_turn: bool,
    ) {
        let mut charges = Vec::with_capacity(responses.len());
        for response in responses {
            let Some(provider_account_id) = response.provider_account_id.clone() else {
                refuse_response(&response, "its launch names no account it ran on");
                continue;
            };
            let spend = compose_one_turn_spend(
                DESCRIPTOR.provider_id(),
                Some(response.model_id.clone()),
                response.service_tier.clone(),
                response.counts,
            );
            let Some(mut spend) = spend else {
                refuse_response(&response, "a count is past the wire's range");
                continue;
            };
            spend.processing_region = processing_region.cloned();
            let request = SessionlessRequest {
                provider: DESCRIPTOR.provider_id(),
                billing_uses_plan: accounts.uses_plan(&provider_account_id),
                provider_account_id,
                credential_generation: None,
                occurred_at: observed_instant(response.observed_at_ms),
                spend,
                sighting: response.export_sighting(),
                billing_turn: if (can_identify_turn || response.turn_id.is_some())
                    && self.turn_costs.get().is_some()
                {
                    compose_billing_turn(&response.conversation_id, response.turn_id.as_deref())
                } else {
                    None
                },
                total_tokens: response.counts.total.and_then(SafeInt::new),
            };
            charges.push(CodexSessionlessCharge { request, response });
        }
        self.submit(charges);
    }

    fn submit(self: &Arc<Self>, charges: Vec<CodexSessionlessCharge>) {
        if charges.is_empty() {
            return;
        }
        let charge = Arc::clone(self);
        self.tasks.spawn(async move { charge.write(charges).await });
    }

    // Writes the waiting charges and `charges`, less each search a plan owes nothing for, in one
    // write; where it fails, or no repricing is registered yet, each waits for the next charge's
    // write, the oldest refused past the bound. A written charge is logged as read for price, and
    // one whose account is being removed or is no longer registered as dropped with it.
    async fn write(&self, charges: Vec<CodexSessionlessCharge>) {
        let pending: Vec<_> = lock(&self.waiting).drain(..).chain(charges).collect();
        let mut plans = BatchPlans::default();
        let mut charges = Vec::with_capacity(pending.len());
        for mut charge in pending {
            let request = &mut charge.request;
            if request.billing_turn.is_some() {
                request.billing_uses_plan = plans
                    .uses_plan(
                        &self.live,
                        &request.provider_account_id,
                        request.billing_uses_plan,
                        &|error| {
                            tracing::warn!(
                                error = &*error as &(dyn Error + 'static),
                                "could not read the sign-in kind for a request"
                            );
                        },
                    )
                    .await;
            }
            charges.push(charge);
        }
        if charges.is_empty() {
            return;
        }
        let written = match self.request_held.port() {
            Some(repricing) => {
                let requests = charges
                    .iter()
                    .map(|charge| charge.request.clone())
                    .collect();
                repricing.sessionless_requests_held(requests).await
            }
            None => Err("no repricing takes an account's spend yet".into()),
        };
        let outcomes = match written {
            Ok(outcomes) => outcomes,
            Err(error) => {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "an account's spend outside any session could not be written; it waits for \
                     the next charge"
                );
                let mut waiting = lock(&self.waiting);
                for charge in charges {
                    log_waiting(&charge.request, &charge.response);
                    if waiting.len() >= KEPT_RESPONSES
                        && let Some(dropped) = waiting.pop_front()
                    {
                        refuse_response(
                            &dropped.response,
                            "its account's spend could not be written",
                        );
                    }
                    waiting.push_back(charge);
                }
                return;
            }
        };
        for (charge, outcome) in charges.iter().zip(outcomes) {
            let (request, response) = (&charge.request, &charge.response);
            if outcome != SessionlessOutcome::AccountGone
                && let (Some(costs), Some(turn)) = (self.turn_costs.get(), &request.billing_turn)
            {
                costs.recorded(turn);
            }
            match outcome {
                SessionlessOutcome::Written => response.log_read_for_price(),
                SessionlessOutcome::PassedOver => {}
                SessionlessOutcome::AccountGone => tracing::info!(
                    conversation_id = response.conversation_id.as_str(),
                    provider_account_id = request.provider_account_id.as_str(),
                    "a codex response's charge outside any session is dropped with its account's \
                     removal"
                ),
            }
        }
    }
}

// Logs `request`, read from `response`, as waiting to be written, with its counts.
fn log_waiting(request: &SessionlessRequest, response: &CodexCompletedResponse) {
    let spend = &request.spend;
    let count = |figure: Option<SafeInt<0>>| figure.map(SafeInt::get);
    tracing::warn!(
        conversation_id = response.conversation_id.as_str(),
        provider_account_id = request.provider_account_id.as_str(),
        model = spend.model_id.as_ref().map(FreeFormText::as_str),
        input_tokens = count(spend.input_tokens),
        output_tokens = count(spend.output_tokens),
        cache_read_tokens = count(spend.cache_read_tokens),
        cache_write_tokens = count(spend.cache_write_tokens),
        reasoning_tokens = count(spend.reasoning_tokens),
        web_search_requests = count(spend.web_search_requests),
        "a codex response's charge outside any session waits to be written"
    );
}

// The instant `observed_at_ms`, in Unix milliseconds, names; now where it is zero, a record that
// carries no time.
fn observed_instant(observed_at_ms: u64) -> WireInstant {
    i64::try_from(observed_at_ms)
        .ok()
        .filter(|observed_at_ms| *observed_at_ms > 0)
        .and_then(|observed_at_ms| jiff::Timestamp::from_millisecond(observed_at_ms).ok())
        .and_then(WireInstant::from_timestamp)
        .unwrap_or_else(WireInstant::now)
}
