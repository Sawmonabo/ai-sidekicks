//! A turn report belongs to the turn that earned it. The account may have moved by the
//! time the report arrives. Resolve the charge against the original rows in the store.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Weak};
use std::time::Duration;

use opentelemetry_proto::tonic::logs::v1::ResourceLogs;
use serde_json::Map;
use sidekicks_contracts::event::usage::{UsageBillingTurn, UsageCostSource};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::cost::UsdMicros;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::ports::RequestHeldListener;
use sidekicks_provider::port::usage_sink::{PricedRequest, PricedUsageRow, UsageSink};
use sidekicks_provider::pricing::BoxedError;
use sidekicks_provider::pricing::decimal::ExactDecimal;
use sidekicks_provider::pricing::quote::reported_dollars;
use sidekicks_provider::pricing::receiver::records::{RecordRefusal, is_text, read_text};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::completed_response::{CODEX_EXPORT, CONVERSATION_KEY};
use super::exports::CODEX_EXPORT_HAND_OFF_DEPTH;
use crate::DESCRIPTOR;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexAccountTimeline;
use stored::{Charge, Coverage, StoredTurn};

mod stored;
mod thread;

const COST_EVENT: &str = "codex.turn_cost";
// Codex's turn-cost worker checks completed turns in batches at this interval.
const SETTLE: Duration = Duration::from_secs(150);
// An initial read, one confirmation and one retry for a delayed provider update.
const CHECK_ROUNDS: u64 = 3;
// Allow the initial read and both confirmation rounds to use a buffered export.
const EXPORT_LIFETIME: Duration = Duration::from_secs(SETTLE.as_secs() * (CHECK_ROUNDS + 1));

/// A bounded intake for the original token readings and the provider's delayed dollar reports.
pub(crate) struct TurnCosts(mpsc::Sender<Message>);

// Only a provider-confirmed identity may receive a whole-turn price.
#[derive(Clone, PartialEq, Eq, Hash)]
struct BillingKey {
    thread_id: BoundedText<1, EVENT_FIELD_MAX_LEN>,
    turn_id: BoundedText<1, EVENT_FIELD_MAX_LEN>,
}

struct Message {
    turn: BillingKey,
    estimate: Option<TurnEstimate>,
}

struct TurnEstimate {
    cost: UsdMicros,
    // A switching service can have more than one payer, even within a single turn.
    fixed_account: Option<ProviderAccountId>,
}

struct Worker {
    pool: Arc<DatabaseReadPool>,
    registry: Weak<CodexServiceRegistry>,
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    held: Arc<PortRegistration<Arc<dyn RequestHeldListener>>>,
    early: HashMap<BillingKey, (Instant, TurnEstimate)>,
    candidates: HashMap<BillingKey, Candidate>,
}

struct Candidate {
    observed: Instant,
    cost: UsdMicros,
    evidence: Evidence,
    charge: Charge,
}

// Other turns can settle between confirmations without changing a directly reported turn.
#[derive(PartialEq, Eq)]
enum Evidence {
    Turn { tokens: u64 },
    Thread(Coverage),
}

impl Evidence {
    fn agrees(&self, current: &Coverage) -> bool {
        match self {
            Self::Turn { tokens } => *tokens == current.turn_tokens,
            Self::Thread(previous) => previous == current,
        }
    }
}

impl TurnCosts {
    /// Starts a single sequencer so an export and an account reply can never post twice.
    pub(crate) fn start(
        services: &DriverServices,
        registry: &Arc<CodexServiceRegistry>,
        tasks: &TaskTracker,
        stop: CancellationToken,
    ) -> Self {
        let (send, read) = mpsc::channel(CODEX_EXPORT_HAND_OFF_DEPTH);
        let worker = Worker {
            pool: Arc::clone(&services.pool),
            registry: Arc::downgrade(registry),
            usage: Arc::clone(&services.ports.usage),
            held: Arc::clone(&services.ports.request_held),
            early: HashMap::new(),
            candidates: HashMap::new(),
        };
        tasks.spawn(async move {
            stop.run_until_cancelled(std::pin::pin!(worker.run(read)))
                .await;
        });
        Self(send)
    }

    /// A reading is durable now. An export for the same turn may have arrived first.
    pub(crate) fn recorded(&self, turn: &UsageBillingTurn) {
        let Some(turn_id) = &turn.turn_id else {
            return;
        };
        let turn = BillingKey {
            thread_id: turn.thread_id.clone(),
            turn_id: turn_id.clone(),
        };
        if self
            .0
            .try_send(Message {
                turn,
                estimate: None,
            })
            .is_err()
        {
            tracing::warn!("a delayed charge remains queued in the store");
        }
    }

    /// Reads only whole-turn prices from a launch whose export has been authenticated.
    pub(super) fn receive(&self, logs: &ResourceLogs, accounts: &CodexAccountTimeline) {
        let fixed_account = match accounts {
            CodexAccountTimeline::Fixed(Some(account)) => Some(account),
            CodexAccountTimeline::Switching(_) => None,
            CodexAccountTimeline::Fixed(None) | CodexAccountTimeline::ApiKey(_) => return,
        };
        for record in logs.scope_logs.iter().flat_map(|scope| &scope.log_records) {
            let fields = &record.attributes;
            if !is_text(fields, "event.name", COST_EVENT) {
                continue;
            }
            let read = || {
                let word = |key| {
                    read_text(fields, key)?
                        .and_then(|text| BoundedText::new(text.to_owned()))
                        .ok_or(RecordRefusal {
                            field: key,
                            reason: "the turn's identity is missing",
                        })
                };
                let turn = BillingKey {
                    thread_id: word(CONVERSATION_KEY)?,
                    turn_id: word("turn.id")?,
                };
                let estimate = read_text(fields, "usage.estimated_usd")?
                    .and_then(ExactDecimal::parse_json_number)
                    .and_then(|amount| reported_dollars(amount).ok())
                    .ok_or(RecordRefusal {
                        field: "usage.estimated_usd",
                        reason: "the turn price is missing or out of range",
                    })?;
                Ok::<_, RecordRefusal>(Message {
                    turn,
                    estimate: Some(TurnEstimate {
                        cost: estimate,
                        fixed_account: fixed_account.cloned(),
                    }),
                })
            };
            match read() {
                Ok(message) => {
                    if self.0.try_send(message).is_err() {
                        tracing::warn!(
                            "the turn cost worker could not take the export and will check the thread"
                        );
                    }
                }
                Err(refusal) => refusal.report(
                    DESCRIPTOR.provider_id(),
                    None,
                    CODEX_EXPORT,
                    COST_EVENT,
                    Map::new(),
                ),
            }
        }
    }
}

impl Worker {
    async fn run(mut self, mut items: mpsc::Receiver<Message>) {
        let mut remaining = CHECK_ROUNDS;
        let mut next = Instant::now() + SETTLE;
        let mut after = None;
        loop {
            tokio::select! {
                message = items.recv() => {
                    let Some(message) = message else { return };
                    if remaining == 0 {
                        next = Instant::now() + SETTLE;
                    }
                    remaining = CHECK_ROUNDS;
                    // A second payer unlocks per-request prices even without a turn export.
                    if let Err(error) = self.outstanding(&message.turn, message.estimate).await {
                        tracing::warn!(
                            error = &*error as &(dyn Error + 'static),
                            "the provider's turn price could not be committed"
                        );
                    }
                }
                () = sleep_until(next), if remaining > 0 => {
                    self.early.retain(|_, (at, _)| at.elapsed() < EXPORT_LIFETIME);
                    let mut support = thread::UsageSupport::default();
                    match self.pending(after.clone()).await {
                        Ok(turns) => {
                            // A full last page needs an empty read to finish this round. It
                            // still needs another round to confirm any cumulative charges.
                            if turns.len() == stored::PAGE {
                                after = turns.last().cloned();
                            } else if turns.is_empty() && after.is_none() {
                                remaining = 0;
                            } else {
                                after = None;
                                remaining -= 1;
                            }
                            for turn in turns {
                                if let Err(error) = self.check(&turn, &mut support).await {
                                    tracing::warn!(
                                        error = &*error as &(dyn Error + 'static),
                                        "the provider's delayed turn charge remains pending"
                                    );
                                }
                            }
                        }
                        Err(error) => {
                            after = None;
                            remaining -= 1;
                            tracing::warn!(
                                error = &*error as &(dyn Error + 'static),
                                "could not read pending turn charges"
                            );
                        }
                    }
                    // Space complete sweeps, yielding between bounded pages for live exports.
                    next = if after.is_some() { Instant::now() } else { Instant::now() + SETTLE };
                    if remaining == 0 {
                        after = None;
                        self.candidates.clear();
                    }
                }
            }
        }
    }

    // Exports and recovery use the same settlement path. Keep an early price across a failed
    // store operation, and never subtract a cumulative total when an exact report is available.
    async fn outstanding(
        &mut self,
        key: &BillingKey,
        mut report: Option<TurnEstimate>,
    ) -> Result<Option<(Charge, Option<UsdMicros>)>, BoxedError> {
        if report.is_some() {
            if self.early.len() >= CODEX_EXPORT_HAND_OFF_DEPTH {
                self.early
                    .retain(|_, (at, _)| at.elapsed() < EXPORT_LIFETIME);
            }
            if (self.early.len() < CODEX_EXPORT_HAND_OFF_DEPTH || self.early.contains_key(key))
                && let Some(cost) = report.take()
            {
                self.early.insert(key.clone(), (Instant::now(), cost));
            }
        }
        if report.is_some() {
            tracing::warn!("the turn charge buffer is full");
        }
        match self.charge(key).await? {
            None => {
                self.candidates.remove(key);
                return Ok(None);
            }
            Some(StoredTurn::Charged) => {}
            Some(StoredTurn::ByRequest) => self.use_list(key).await?,
            Some(StoredTurn::Pending(charge)) => {
                let estimate = report.as_ref().or_else(|| {
                    self.early
                        .get(key)
                        .filter(|(at, _)| at.elapsed() < EXPORT_LIFETIME)
                        .map(|(_, estimate)| estimate)
                });
                match estimate.filter(|_| !charge.native) {
                    Some(TurnEstimate {
                        cost,
                        fixed_account: Some(account),
                    }) if *account == charge.row.provider_account_id => {
                        self.commit(charge, *cost).await?;
                    }
                    Some(TurnEstimate {
                        cost,
                        fixed_account: None,
                    }) => {
                        return Ok(Some((charge, Some(*cost))));
                    }
                    _ => {
                        self.early.remove(key);
                        return Ok(Some((charge, None)));
                    }
                }
            }
        }
        self.early.remove(key);
        self.candidates.remove(key);
        Ok(None)
    }

    async fn commit(&self, charge: Charge, cost: UsdMicros) -> Result<(), BoxedError> {
        // One event anchors the whole turn to the account and run that paid for it. Other
        // readings keep their tokens and carry no invented request-level share.
        let Some(session_id) = charge.session else {
            return self
                .held
                .require_port()?
                .record_sessionless_cost(charge.row.event_id, cost)
                .await;
        };
        self.usage
            .require_port()?
            .record_cost(PricedRequest {
                session_id,
                model_id: charge.model,
                cost_source: UsageCostSource::ProviderReported,
                rows: vec![PricedUsageRow {
                    row: charge.row,
                    cost_usd_micros: cost,
                }],
            })
            .await
    }
}
