//! Claude Code's telemetry export read for price: the register of each session process's export,
//! its export status, the reader the receiver hands each export, and the filing of the requests
//! Claude Code's own figure leaves out on the run that held the session's turn when each began.
//!
//! Every request with an `api_request` record is inside the `costUSD` of the `result` after it,
//! which the stream prices, so the export prices only a request with its span alone (the
//! client-side auto-mode check) and a record no `result` states (a call after the process's last
//! `result`). A record or span naming another session than its process's is refused and counted.
//! The receiver holds the registration through all reads admitted before the bearer expired.
//! The process's final batch is decided only after both its stream and those reads have ended.

use std::collections::HashMap;
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::future::{BoxFuture, ready};
use serde_json::Map;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner, UsageSink};
use sidekicks_provider::pricing::export_status::ExportStatusTracker;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_provider::pricing::receiver::bearers::{TelemetryBearer, TelemetryHolderId};
use sidekicks_provider::pricing::receiver::records::RecordRefusal;
use sidekicks_provider::pricing::receiver::{TelemetryExport, TelemetryExportReader};
use sidekicks_provider::usage_delta_accountant::{
    MeteredUsageDelta, UsageRequestFacts, meter_from_zero,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::unix_time::read_unix_time_ms;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use self::records::{
    CLAUDE_EXPORT, ClaudeExportedRequest, read_claude_record_requests, read_claude_span_requests,
};
use self::requests::{ClaudeHelperRequest, ClaudeProcessRequests, OPEN_REQUESTS_KEPT};
use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeDeliveryStream;
use crate::pricing::{ClaudeResultPricing, price_claude_rows, recorded_for_price};
use crate::run::routes::ClaudeRunRoutes;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::process::account::ClaudeProcessAccount;

mod records;
mod requests;

/// Claude Code's log and trace batch interval, which every process's settings document sets.
pub(crate) const CLAUDE_EXPORT_INTERVAL: Duration = Duration::from_secs(1);

/// The driver's register of its session processes' exports, by the holder each process's token
/// was minted for, and what files the requests it decides.
pub(crate) struct ClaudeExports {
    scheduler: Arc<Scheduler>,
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    pricing: Arc<LivePricing>,
    // Held only to look up, add or take out a process, never across an await.
    processes: Mutex<HashMap<TelemetryHolderId, Arc<ClaudeProcessExport>>>,
    // Each filing run off a read export or a reaped process, waited out at the daemon's stop.
    filings: TaskTracker,
}

/// One session process's export: the session it runs, the routes its turns are held on, the
/// account it runs on, its export status and its undecided requests.
pub(crate) struct ClaudeProcessExport {
    session_id: SessionId,
    provider_session_id: String,
    routes: Arc<ClaudeRunRoutes>,
    account: ClaudeProcessAccount,
    tracker: ExportStatusTracker,
    // Only this process's posted billing warning enables an outage report.
    billed_checks: OnceLock<Weak<ClaudeDeliveryStream>>,
    reported_or_filing: Arc<AtomicBool>,
    // Taken once at stream end, or by the registration if setup failed.
    reads: Mutex<Option<CancellationToken>>,
    _filing: TaskTrackerToken,
    // Held only to read or change the requests, never across an await.
    requests: Mutex<ClaudeProcessRequests>,
}

/// A session process's place in the register while it lives; its drop decides what a process
/// its session's task never ended still holds.
pub(crate) struct ClaudeExportRegistration {
    exports: Weak<ClaudeExports>,
    holder: TelemetryHolderId,
}

impl Drop for ClaudeExportRegistration {
    fn drop(&mut self) {
        if let Some(exports) = self.exports.upgrade() {
            drop(exports.reap(self.holder));
        }
    }
}

impl ClaudeExports {
    /// A register whose processes' export checks run on `scheduler`, filing through `usage` and
    /// pricing through `pricing`.
    pub(crate) fn new(
        scheduler: Arc<Scheduler>,
        usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
        pricing: Arc<LivePricing>,
    ) -> Self {
        Self {
            scheduler,
            usage,
            pricing,
            processes: Mutex::default(),
            filings: TaskTracker::new(),
        }
    }

    /// The live pricing every Claude request is priced through.
    pub(crate) fn pricing(&self) -> &Arc<LivePricing> {
        &self.pricing
    }

    /// The process revokes its token at reap. Already authenticated exports can finish
    /// reading their bodies without extending admission to any new requests.
    pub(crate) fn hold_reads(bearer: &TelemetryBearer) -> CancellationToken {
        let drained = CancellationToken::new();
        bearer.keep_during_reads(Arc::new(drained.clone().drop_guard()));
        drained
    }

    /// Registers `holder`, the process running `provider_session_id` for `session_id` on
    /// `account` with its turns held on `routes`, with a fresh export status, until the
    /// registration answered drops.
    pub(crate) fn register(
        self: &Arc<Self>,
        holder: TelemetryHolderId,
        session_id: SessionId,
        provider_session_id: String,
        routes: Arc<ClaudeRunRoutes>,
        account: ClaudeProcessAccount,
        reads: CancellationToken,
    ) -> ClaudeExportRegistration {
        let process = Arc::new(ClaudeProcessExport {
            session_id,
            provider_session_id,
            routes,
            account,
            reads: Mutex::new(Some(reads)),
            _filing: self.filings.token(),
            tracker: ExportStatusTracker::new(Arc::clone(&self.scheduler), CLAUDE_EXPORT_INTERVAL),
            billed_checks: OnceLock::new(),
            reported_or_filing: Arc::default(),
            requests: Mutex::new(ClaudeProcessRequests::new(
                CLAUDE_EXPORT_INTERVAL,
                OPEN_REQUESTS_KEPT,
            )),
        });
        lock(&self.processes).insert(holder, process);
        ClaudeExportRegistration {
            exports: Arc::downgrade(self),
            holder,
        }
    }

    /// Called after process shutdown. The driver's deadline bounds this drain, including
    /// any final batch the receiver already admitted.
    pub(crate) async fn stop(&self) {
        self.filings.close();
        self.filings.wait().await;
    }

    // The registered process of `holder`.
    fn process(&self, holder: TelemetryHolderId) -> Option<Arc<ClaudeProcessExport>> {
        lock(&self.processes).get(&holder).cloned()
    }

    /// Only the actual provider warning is evidence. A new process has to
    /// report billing again even when it resumes the same conversation.
    pub(crate) fn billed_checks(
        &self,
        holder: TelemetryHolderId,
        delivery: &Arc<ClaudeDeliveryStream>,
    ) {
        if let Some(process) = self.process(holder) {
            process
                .billed_checks
                .get_or_init(|| Arc::downgrade(delivery));
            if lock(&process.requests).reviewed_request {
                process.observe_outage(&self.filings);
            }
        }
    }

    /// `holder`'s stream showed a frame of a message metered as `delta`: its message is kept as
    /// the twin of a record no `result` states, and its region for the helper requests priced
    /// after it.
    pub(crate) fn streamed(
        &self,
        holder: TelemetryHolderId,
        delta: &MeteredUsageDelta,
        is_reviewed: bool,
    ) {
        if let Some(process) = self.process(holder) {
            let mut requests = lock(&process.requests);
            let first_reviewed = is_reviewed && !requests.reviewed_request;
            requests.reviewed_request |= is_reviewed;
            requests.streamed(
                (delta.thread_id != process.provider_session_id)
                    .then_some(delta.thread_id.as_str()),
                delta.request.request_key.as_ref().map(BoundedText::as_str),
                delta.request.model_id.as_ref(),
                &delta.axis_deltas,
                delta.request.processing_region.clone(),
                Instant::now(),
            );
            drop(requests);
            if first_reviewed {
                process.observe_outage(&self.filings);
            }
        }
    }

    /// A lead result ends this turn's export check. Only a result with
    /// model usage can settle the amounts still held for pairing.
    pub(crate) fn result_received(&self, holder: TelemetryHolderId, has_usage: bool) {
        let Some(process) = self.process(holder) else {
            return;
        };
        let now = Instant::now();
        let (reviewed, made_request_since) = {
            let mut requests = lock(&process.requests);
            (
                requests.reviewed_request,
                requests.result_received(read_unix_time_ms(), now, has_usage),
            )
        };
        let settled = process.tracker.turn_settled(
            made_request_since.is_some(),
            made_request_since.unwrap_or(now),
        );
        if reviewed {
            process.observe_outage(&self.filings);
        }
        if let Err(error) = settled {
            // Only a stopped scheduler refuses, and the daemon is stopping with it.
            tracing::debug!(
                error = &error as &(dyn Error + 'static),
                "a claude code process's export check could not be armed"
            );
        }
    }

    /// The last stream frame has been processed. Wait for ordinary filing here, but
    /// never hold up a restart on an in-flight request body.
    pub(crate) async fn process_ended(self: &Arc<Self>, holder: TelemetryHolderId) {
        if let Some(filing) = self.reap(holder)
            && let Err(error) = filing.await
        {
            tracing::warn!(%error, "a Claude Code process's usage could not be filed");
        }
    }

    // A failed adoption can end the registration instead of the session task. Only
    // the first ending takes the read guard. No lock crosses the wait or the write.
    fn reap(self: &Arc<Self>, holder: TelemetryHolderId) -> Option<tokio::task::JoinHandle<()>> {
        let process = self.process(holder)?;
        let reads = lock(&process.reads).take()?;
        let ready = reads.is_cancelled();
        let exports = Arc::clone(self);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            lock(&self.processes).remove(&holder);
            tracing::warn!("Claude Code usage cannot be filed after the runtime ends");
            return None;
        };
        let filing = self.filings.spawn_on(
            async move {
                reads.cancelled().await;
                let decided = lock(&process.requests).take_all();
                let batch = process.meter_batch(decided);
                file(&exports.usage, &exports.pricing, process.session_id, batch).await;
                let mut processes = lock(&exports.processes);
                processes.remove(&holder);
                if !processes.values().any(|other| {
                    other.session_id == process.session_id
                        && Arc::ptr_eq(&other.routes, &process.routes)
                }) {
                    process.routes.release_turn_holdings(process.session_id);
                }
            },
            &runtime,
        );
        ready.then_some(filing)
    }

    // Reads one export of `holder`'s process: its export status marked arriving, each request it
    // states held, each that names another session refused, and those now due filed off the
    // receiver's answer.
    fn read_export(&self, holder: TelemetryHolderId, export: &TelemetryExport) {
        let Some(process) = self.process(holder) else {
            tracing::debug!(
                holder = holder.number(),
                "an export of a claude code process no session holds is passed over; its own \
                 result prices its requests"
            );
            return;
        };
        process.tracker.export_arrived(|_stops| {});
        let account = process.account.read();
        let mut exported = Vec::new();
        let mut interactions = Vec::new();
        match export {
            TelemetryExport::Logs(request) => {
                for resource_logs in &request.resource_logs {
                    exported.extend(read_claude_record_requests(resource_logs, account.as_ref()));
                }
            }
            TelemetryExport::Traces(request) => {
                for resource_spans in &request.resource_spans {
                    let (requests, read) =
                        read_claude_span_requests(resource_spans, account.as_ref());
                    exported.extend(requests);
                    interactions.extend(read);
                }
            }
        }
        let now = Instant::now();
        let decided = {
            let mut requests = lock(&process.requests);
            for interaction in interactions {
                requests.interaction(interaction);
            }
            let mut decided = Vec::new();
            for request in exported {
                if request.session_id == process.provider_session_id {
                    decided.extend(requests.take(request, now));
                } else {
                    refuse_other_session(&request, account.as_ref());
                }
            }
            decided.extend(requests.take_due(now));
            decided
        };
        if !decided.is_empty() {
            // Resolve bindings before the last process releases its route history.
            let batch = process.meter_batch(decided);
            let (usage, pricing) = (Arc::clone(&self.usage), Arc::clone(&self.pricing));
            self.filings.spawn(async move {
                file(&usage, &pricing, process.session_id, batch).await;
            });
        }
    }
}

impl ClaudeProcessExport {
    // A gap can already be confirmed when a Reviewed turn starts, or its
    // settlement can arm the first check. Let that same check decide.
    fn observe_outage(&self, filings: &TaskTracker) {
        let Some(delivery) = self.billed_checks.get() else {
            return;
        };
        if self.reported_or_filing.load(Ordering::Acquire) {
            return;
        }
        let session_id = self.session_id;
        let delivery = Weak::clone(delivery);
        let reporting = Arc::clone(&self.reported_or_filing);
        let filings = filings.clone();
        self.tracker.on_current_export_gap(move || {
            let Some(delivery) = delivery.upgrade() else {
                return;
            };
            if !reporting.swap(true, Ordering::AcqRel) {
                filings.spawn(async move {
                    if !delivery.report_unpriced_checks(session_id).await {
                        reporting.store(false, Ordering::Release);
                    }
                });
            }
        });
    }

    fn meter_batch(&self, decided: Vec<ClaudeHelperRequest>) -> Vec<MeteredUsage> {
        let mut batch = Vec::with_capacity(decided.len());
        for helper in decided {
            helper.request.log_read_for_price();
            if let Some(sequence) = helper.sequence
                && sequence != helper.turns_before + 1
            {
                tracing::debug!(
                    request_id = helper.request.request_id.as_str(),
                    sequence,
                    turns_before = helper.turns_before,
                    "a Claude Code request's interaction sequence differs from its starting turn"
                );
            }
            batch.extend(self.meter(helper));
        }
        batch
    }

    // `helper` metered as one request on the session's thread and placed: on the helper's own run
    // where its agent has a child run, on the run that held the turn when it began, else as the
    // session's own on its latest run's binding. `None` when no usage or no proven payer.
    fn meter(&self, helper: ClaudeHelperRequest) -> Option<MeteredUsage> {
        let ClaudeHelperRequest {
            request,
            started_at_ms,
            region,
            ..
        } = helper;
        let helper_run = request.agent_id.as_deref().and_then(|agent_id| {
            let (_, route) = self.routes.child_route_for(self.session_id, agent_id)?;
            let owner = SubagentId::new(agent_id.to_owned())
                .map_or(MeteredUsageOwner::Run, MeteredUsageOwner::Helper);
            Some((route.binding_id, owner))
        });
        let (binding_id, owner) = match helper_run {
            Some((binding_id, owner)) => (Some(binding_id), owner),
            None => match self
                .routes
                .lead_run_at(self.session_id, started_at_ms)
                .filter(|_| !request.is_standalone)
            {
                Some(run) => (Some(run.binding_id), MeteredUsageOwner::Run),
                None => (
                    self.routes.latest_lead_binding(self.session_id),
                    MeteredUsageOwner::Session,
                ),
            },
        };
        let Some(account) = self.account.read_at(started_at_ms) else {
            RecordRefusal {
                field: "request_id",
                reason: "the process cannot identify the account that started the request",
            }
            .report(
                DESCRIPTOR.provider_id(),
                None,
                CLAUDE_EXPORT,
                request.source.wire_type(),
                Map::new(),
            );
            return None;
        };
        let provider_account_id = Some(account);
        let facts = UsageRequestFacts {
            model_id: Some(request.model_id),
            model_source: None,
            request_key: BoundedText::new(request.request_id),
            speed: request.speed,
            processing_region: region,
            cache_write_extended_tokens: request.cache_write_extended_tokens,
            web_search_requests: None,
            thread_speed: None,
        };
        let delta = meter_from_zero(
            DESCRIPTOR.provider_id(),
            self.provider_session_id.clone(),
            request.counts,
            facts,
        );
        (!delta.is_unchanged()).then_some(MeteredUsage {
            session_id: self.session_id,
            binding_id,
            owner,
            delta,
            provider_account_id,
        })
    }
}

// Record the batch in one handover. Only rows actually written are priced.
async fn file(
    usage: &PortRegistration<Arc<dyn UsageSink>>,
    live_pricing: &LivePricing,
    session_id: SessionId,
    batch: Vec<MeteredUsage>,
) {
    let Some(sink) = usage.port().filter(|_| !batch.is_empty()) else {
        return;
    };
    let mut pricing = ClaudeResultPricing::default();
    let deltas: Vec<_> = batch.iter().map(|usage| usage.delta.clone()).collect();
    for (row, delta) in sink
        .record_metered_together(batch)
        .await
        .into_iter()
        .zip(deltas)
    {
        match row.map(|row| recorded_for_price(session_id, &delta, row)) {
            Ok(Some(kept)) => pricing.keep(kept),
            Ok(None) => {}
            Err(error) => record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "an exported request's usage",
                &*error,
            ),
        }
    }
    price_claude_rows(live_pricing, session_id, pricing.take_all()).await;
}

// Refuses and counts `request`, which names a session its process, on `provider_account_id`'s
// account, does not run: a process its token was not minted for exported under it.
fn refuse_other_session(
    request: &ClaudeExportedRequest,
    provider_account_id: Option<&ProviderAccountId>,
) {
    RecordRefusal {
        field: "session.id",
        reason: "it names a session the process its token was minted for does not run",
    }
    .report(
        DESCRIPTOR.provider_id(),
        provider_account_id,
        CLAUDE_EXPORT,
        request.source.wire_type(),
        Map::new(),
    );
    tracing::debug!(
        request_id = request.request_id.as_str(),
        "a claude code request naming another session was refused"
    );
}

impl TelemetryExportReader for ClaudeExports {
    fn read_telemetry_export(
        &self,
        holder: TelemetryHolderId,
        export: TelemetryExport,
    ) -> BoxFuture<'_, ()> {
        self.read_export(holder, &export);
        Box::pin(ready(()))
    }
}

#[cfg(test)]
mod tests;
