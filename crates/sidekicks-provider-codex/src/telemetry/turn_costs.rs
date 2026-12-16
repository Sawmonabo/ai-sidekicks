//! A turn report belongs to the turn that earned it. The account may have moved by the
//! time the report arrives. Resolve the charge against the original rows in the store.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use opentelemetry_proto::tonic::logs::v1::ResourceLogs;
use serde_json::Map;
use sidekicks_contracts::event::usage::{UsageBillingTurn, UsageCostSource};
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
use stored::Charge;

mod stored;
mod thread;

const COST_EVENT: &str = "codex.turn_cost";
// Codex's turn-cost worker checks completed turns in batches at this interval.
const SETTLE: Duration = Duration::from_secs(150);

/// A bounded intake for the original token readings and the provider's delayed dollar reports.
pub(crate) struct TurnCosts(mpsc::Sender<Message>);

struct Message {
    turn: UsageBillingTurn,
    estimate: Option<UsdMicros>,
}

struct Worker {
    pool: Arc<DatabaseReadPool>,
    registry: Weak<CodexServiceRegistry>,
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    held: Arc<PortRegistration<Arc<dyn RequestHeldListener>>>,
    early: HashMap<UsageBillingTurn, (Instant, UsdMicros)>,
    candidates: HashMap<UsageBillingTurn, (Instant, UsdMicros)>,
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
            stop.run_until_cancelled(worker.run(read)).await;
        });
        Self(send)
    }

    /// A reading is durable now. An export for the same turn may have arrived first.
    pub(crate) fn recorded(&self, turn: UsageBillingTurn) {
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
    pub(super) fn receive(&self, logs: &ResourceLogs) {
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
                let turn = UsageBillingTurn {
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
                    estimate: Some(estimate),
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
        // One recovery pass after startup. The next check is armed only by unsettled work.
        let mut checks = 3;
        let mut next = Instant::now() + SETTLE;
        let mut after = None;
        loop {
            tokio::select! {
                message=items.recv()=>{
                    let Some(message)=message else{return};
                    if checks==0{next=Instant::now()+SETTLE;}
                    checks=3;
                    if let Err(error)=self.report(message).await{
                        tracing::warn!(%error,"the provider's turn price could not be committed");
                    }
                }
                ()=sleep_until(next),if checks>0=>{
                    self.early.retain(|_,(at,_)| at.elapsed()<2*SETTLE);
                    self.candidates.retain(|_,(at,_)| at.elapsed()<4*SETTLE);
                    match self.pending(after.take()).await{
                        Ok(turns)=>{
                            if turns.len()==stored::PAGE {
                                after=turns.last().cloned();
                            }else if turns.is_empty() && self.candidates.is_empty(){
                                checks=0;
                            }else{
                                checks-=1;
                            }
                            for turn in turns{
                                if let Err(error)=self.check(&turn).await{
                                    tracing::warn!(%error,"the provider's delayed turn charge remains pending");
                                }
                            }
                        }
                        Err(error)=>{
                            checks-=1;
                            tracing::warn!(%error,"could not read pending turn charges");
                        }
                    }
                    next=Instant::now()+SETTLE;
                }
            }
        }
    }

    async fn report(&mut self, message: Message) -> Result<(), BoxedError> {
        let Message { turn, estimate } = message;
        let Some(estimate) = estimate.or_else(|| self.early.remove(&turn).map(|(_, cost)| cost))
        else {
            return Ok(());
        };
        match self.charge(&turn).await? {
            Some(charge) if charge.settled || charge.native => {}
            Some(charge) => self.commit(charge, estimate).await?,
            None if self.early.len() < CODEX_EXPORT_HAND_OFF_DEPTH => {
                self.early.insert(turn, (Instant::now(), estimate));
            }
            None => tracing::warn!("an early turn charge has no matching usage row"),
        }
        Ok(())
    }

    async fn commit(&self, charge: Charge, cost: UsdMicros) -> Result<(), BoxedError> {
        // One event anchors the whole turn to the account and run that paid for it. Other
        // readings keep their tokens and carry no invented request-level share.
        self.usage
            .require_port()?
            .record_cost(PricedRequest {
                session_id: charge.session,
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
