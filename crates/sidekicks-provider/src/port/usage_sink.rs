//! Where a provider's metered usage, the price of each request it metered, and its account's quota
//! windows go, a turn's push and an account read's whole set alike, and the sums the daemon already
//! reported for a thread a resumed session meters on from. Recording a reading answers the event it
//! became, so a priced request can name its rows, or nothing where the reading's sighting was
//! passed over as a later sighting of a request already priced. The readings one source hands over
//! together are recorded together, so the store can commit them as one. The usage service
//! registers it once it runs; until then a reading meters against a zero base and its delta goes
//! nowhere.

use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use jiff::Timestamp;
use sidekicks_contracts::event::usage::UsageCostSource;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;

use crate::account::observer::UsageReadGate;
use crate::usage_delta_accountant::{MeteredUsageDelta, UsageAxisCounts};

/// A provider that also files sparse pushes can order a complete account write with them.
pub trait QuotaFiling: Send + Sync {
    /// Apply the observer's usage-read holds to the driver's own requests too.
    fn watch_reads(&self, gate: UsageReadGate);

    /// This provider can explicitly authorize ordinary usage on a complete read.
    fn requires_usage_permission(&self) -> bool;

    /// Keep the read's dispatch evidence until this home flight files or abandons it.
    /// Dropping the handle releases only this read, including on timeout or cancellation.
    fn track_read(&self, account: &ProviderAccountId) -> Arc<dyn Send + Sync>;

    /// Incorporate any pushes that arrived during this read. The returned receipt
    /// holds only the filing turn. Drop it on failure or call it after the write.
    fn prepare(
        &self,
        account: ProviderAccountId,
        observed_generation: CredentialGeneration,
        windows: Vec<ProviderQuotaWindow>,
    ) -> BoxFuture<'_, PreparedQuota<'_>>;
}

/// One complete set and the receipt for precisely those windows.
pub struct PreparedQuota<'a> {
    /// The final windows for the account write.
    pub windows: Vec<ProviderQuotaWindow>,
    /// Advance duplicate suppression only after successful recording.
    pub recorded: Box<dyn FnOnce() + Send + 'a>,
}

/// Which omitted meters a quota report retires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuotaCoverage {
    /// The account's entire set, including an explicit empty set.
    #[default]
    Whole,
    /// A complete list for one kind of scoped meter. Other meters are sparse.
    Scoped(&'static str),
    /// A partial account read only confirms the windows it includes.
    PartialProbe,
    /// Each named meter in a turn update stands alone.
    Sparse,
}

impl QuotaCoverage {
    /// Whether omitted meters in the reported scope must be retired.
    #[must_use]
    pub fn replaces_set(self) -> bool {
        matches!(self, Self::Whole | Self::Scoped(_))
    }
}

/// Evidence of the credential that produced a reading.
pub enum QuotaCredential {
    /// Captured before launch or returned by the guarded account observation.
    Generation(CredentialGeneration),
    /// The live service's original login checks the generation at intake.
    Login(Box<dyn FnOnce(CredentialGeneration) -> bool + Send + Sync>),
}

impl QuotaCredential {
    /// Check the existing account snapshot before filing any window.
    #[must_use]
    pub fn matches(self, generation: CredentialGeneration) -> bool {
        match self {
            Self::Generation(original) => original == generation,
            Self::Login(check) => check(generation),
        }
    }
}

/// A single provider reading, bound to the credential that produced it.
pub struct QuotaReport {
    /// The original launch, login or probe.
    pub credential: QuotaCredential,
    /// Which omitted windows the provider confirmed are gone.
    pub coverage: QuotaCoverage,
    /// The windows the provider supplied.
    pub windows: Vec<ProviderQuotaWindow>,
}

impl QuotaReport {
    /// A turn push only updates named meters on the original credential.
    #[must_use]
    pub fn push(generation: CredentialGeneration, windows: Vec<ProviderQuotaWindow>) -> Self {
        Self {
            credential: QuotaCredential::Generation(generation),
            coverage: QuotaCoverage::Sparse,
            windows,
        }
    }
}

/// One quota window a provider reported for an account: the provider's own name for the limit, the
/// window's length in minutes or, where the provider sent none, the label it is named by, the
/// share of it used in percent, and when it resets where said.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderQuotaWindow {
    /// The provider's own name for the limit.
    pub limit_id: String,
    /// The window's length in minutes; `None` where the provider sent none.
    pub window_mins: Option<i64>,
    /// The provider's display label, required on a window sent with no length.
    pub label: Option<String>,
    /// The share of the window used, in percent.
    pub used_percent: f64,
    /// When the window resets, where the provider said.
    pub resets_at: Option<Timestamp>,
}

/// Whose usage a metered delta is: the binding's run's own, a helper's the provider attributes it
/// to, which counts toward the helper's own run, or the session's own beside its runs, which is
/// charged to the binding's account and counts toward no run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MeteredUsageOwner {
    /// The binding's run.
    Run,
    /// The helper the provider attributes the reading to on the binding's run.
    Helper(SubagentId),
    /// A delayed reading of an identified helper run, even if the helper has since resumed.
    HelperRun {
        /// The provider's helper identity.
        subagent_id: SubagentId,
        /// The helper's original own run.
        run_id: RunId,
    },
    /// The session's own spend beside its runs, counted toward no run: a throwaway copy of its
    /// conversation (a side question, or the summary a hand-over to another provider asks for), or
    /// a pass that names the session.
    Session,
}

/// One metered per-turn delta and where it came from: the session, the binding the reading came
/// on, whose run and account the record looks up, whose usage it is, and the account it ran on
/// where that is not the binding's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeteredUsage {
    /// The session.
    pub session_id: SessionId,
    /// The original binding, when known. Only session spend with an explicit payer
    /// can be filed without a binding after the process or its run has ended.
    pub binding_id: Option<RuntimeBindingId>,
    /// Whose usage the reading is.
    pub owner: MeteredUsageOwner,
    /// The delta.
    pub delta: MeteredUsageDelta,
    /// The account the reading ran on, charged in place of the binding's; `None` for a reading
    /// charged to its binding's account.
    pub provider_account_id: Option<ProviderAccountId>,
}

/// A token row the record wrote, and the run, account and helper it charged it to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedUsage {
    /// The row's `usage.tokenCount.recorded` event.
    pub event_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The run the row was counted toward, `None` for the session's own spend.
    pub run_id: Option<RunId>,
    /// The account the row was charged to.
    pub provider_account_id: ProviderAccountId,
    /// The helper the row was attributed to, where one was.
    pub subagent_id: Option<SubagentId>,
}

/// One request priced on a session: its model, where its figure came from, and each of its token
/// rows with that row's share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PricedRequest {
    /// The session.
    pub session_id: SessionId,
    /// The model the request was priced at.
    pub model_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Where the figure came from.
    pub cost_source: UsageCostSource,
    /// The request's token rows, each with its share of the price.
    pub rows: Vec<PricedUsageRow>,
}

/// One token row of a priced request and its share of the price.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PricedUsageRow {
    /// The row.
    pub row: RecordedUsage,
    /// Its share, in whole micro-dollars.
    pub cost_usd_micros: UsdMicros,
}

/// What recording one reading answers: its row, `None` where nothing was written, or why it was
/// not recorded.
pub type RecordedReading = Result<Option<RecordedUsage>, Box<dyn Error + Send + Sync>>;

/// The daemon's usage record as the drivers reach it, registered through a `PortRegistration`.
pub trait UsageSink: Send + Sync {
    /// Records one metered per-turn delta, stamped with its account's credential generation as
    /// the accounts store holds it at the write, and answers the row's event and the run, account
    /// and helper it was charged to; `None` where the dispatch wrote nothing or the delta's
    /// sighting was passed over, its mark written on the request's record. Fails as the binding
    /// cannot be read or the row or the mark cannot be written.
    fn record_metered(
        &self,
        metered: MeteredUsage,
    ) -> BoxFuture<'_, Result<Option<RecordedUsage>, Box<dyn Error + Send + Sync>>>;

    /// Records each delta of `batch`, the readings one source handed over together, as
    /// [`UsageSink::record_metered`] does, with every write queued before any is awaited, so the
    /// store commits them together, each keeping its own refusal; answers each reading's row or its
    /// failure, in the batch's order. A sink that writes one reading at a time records them in
    /// turn.
    fn record_metered_together(
        &self,
        batch: Vec<MeteredUsage>,
    ) -> BoxFuture<'_, Vec<RecordedReading>> {
        Box::pin(async move {
            let mut recorded = Vec::with_capacity(batch.len());
            for metered in batch {
                recorded.push(self.record_metered(metered).await);
            }
            recorded
        })
    }

    /// Records one priced request: one `usage.cost.updated` per account its rows name, in the
    /// order the accounts first appear, each naming that account's rows and their sum, on the
    /// session with no binding, so a request priced after its run ended is still recorded. The
    /// request's events are written together or not at all. A request with no rows records
    /// nothing. Fails as a sum passes the wire's integer or the events cannot be written.
    fn record_cost(
        &self,
        request: PricedRequest,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// Record a report while its credential still owns the account. Fails if the windows
    /// cannot be written.
    fn record_quota_windows(
        &self,
        provider: ProviderId,
        provider_account_id: ProviderAccountId,
        report: QuotaReport,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;

    /// The cumulative counts the daemon already reported under `thread_id` on `session_id`, each
    /// axis as the provider counted it, the base a resumed thread meters from; empty counts when
    /// it reported none. Fails when the record is unreadable.
    fn read_prior_emitted(
        &self,
        session_id: SessionId,
        thread_id: String,
    ) -> BoxFuture<'_, Result<UsageAxisCounts, Box<dyn Error + Send + Sync>>>;

    /// The thread tier of `session_id`'s latest row that carries one at or before `at`, the tier
    /// a helper's request made then is priced at; `None` where no such row carries one. Fails when
    /// the record is unreadable.
    fn read_thread_speed_at(
        &self,
        session_id: SessionId,
        at: WireInstant,
    ) -> BoxFuture<'_, Result<Option<String>, Box<dyn Error + Send + Sync>>>;

    /// The run of `session_id`'s latest row of its own, a helper's aside, at or before `at`: the
    /// run that held the session's turn then, which a request read later is filed on; `None`
    /// where that row has no run or no row is stored by then. Fails when the record is unreadable.
    fn read_run_at(
        &self,
        session_id: SessionId,
        at: WireInstant,
    ) -> BoxFuture<'_, Result<Option<RunId>, Box<dyn Error + Send + Sync>>>;
}
