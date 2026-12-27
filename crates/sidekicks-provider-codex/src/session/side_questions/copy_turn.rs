//! Reading a throwaway turn's frames: its reply, its usage metered against a base of its own at
//! the model it runs and the tier its start declared, and how the turn ended; and filing each
//! metered reading as the session's own, recorded and priced through the driver's live pricing.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::event::usage::UsageSightingSource;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner, UsageSink};
use sidekicks_provider::usage_delta_accountant::{
    CumulativeUsageReading, MeteredUsageDelta, ThreadBaseEstablishment, UsageAxisCounts,
    UsageDeltaAccountant, UsageRequestFacts,
};
use sidekicks_std::port_registration::PortRegistration;

use super::CodexSideQuestions;
use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    AGENT_MESSAGE_ITEM_TYPE, ITEM_COMPLETED_METHOD, THREAD_TOKEN_USAGE_UPDATED_METHOD,
    TURN_COMPLETED_METHOD,
};
use crate::pricing::{CodexRecorderPricing, compose_codex_request_facts};
use crate::service::supervisor::CodexService;
use crate::session::state::CodexSessionRecord;
use crate::telemetry::sighting::compose_codex_sighting;
use crate::token_usage::read_codex_token_usage;
use crate::transport::connection::read_codex_object;
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};
use crate::turn_evidence::CodexTurnStatus;
use crate::web_search::CodexWebSearch;

/// Why a copy's turn gave no answer when Codex named no error.
const NO_ANSWER_DETAIL: &str = "The copy's turn ended with no answer.";

// The members of a copy's frame the copy reads.
#[derive(Deserialize)]
struct CopyFrame {
    item: Option<CopyItem>,
    turn: Option<CopyTurn>,
}

#[derive(Deserialize)]
struct CopyItem {
    #[serde(rename = "type")]
    item_type: Option<String>,
    text: Option<String>,
    phase: Option<String>,
}

/// How a copy's turn ended, as its frame read.
#[derive(Deserialize)]
pub(crate) struct CopyTurn {
    status: Option<String>,
    /// Codex's error, where the turn failed with one.
    pub(crate) error: Option<Value>,
}

/// What one frame of a copy's turn says.
pub(crate) enum CopyFrameReading {
    /// The copy's reply.
    Reply(String),
    /// A usage reading, metered against the copy's own base.
    Usage(Box<MeteredUsageDelta>),
    /// The turn ended, as the frame's turn reads where it carried one.
    Ended(Option<CopyTurn>),
    /// Nothing the copy reads.
    Other,
}

/// The meter of one throwaway turn's thread: its usage readings stamped with the facts of the
/// model it runs and the tier its start declared, and metered through an accountant of its own,
/// based at its first reading's total less that reading's own request, so a fork's restored
/// figures, which Codex seeds the copy's total with, are never counted as its spend.
pub(crate) struct CopyTurnMeter {
    /// The turn's thread.
    pub(crate) thread_id: String,
    request: UsageRequestFacts,
    accountant: UsageDeltaAccountant,
}

/// Where the session's own metered usage goes: the usage record, once registered, on the session's
/// binding under its account, each row priced through the driver's live pricing.
#[derive(Clone)]
pub(crate) struct SessionUsageFiling {
    /// The usage record.
    pub(crate) usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    /// The session.
    pub(crate) session_id: SessionId,
    /// The binding the rows are recorded on.
    pub(crate) binding_id: RuntimeBindingId,
    /// The account the spend is charged to, which a refused record is reported under.
    pub(crate) provider_account_id: ProviderAccountId,
    /// What prices the rows, one region read per service.
    pub(crate) pricing: CodexRecorderPricing,
}

/// A copy's turn that ended with no answer, with Codex's own words for it where it gave any, any
/// credential they quote masked.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.as_deref().unwrap_or(NO_ANSWER_DETAIL))]
pub(crate) struct CopyTurnFailure(Option<String>);

impl CodexSideQuestions {
    /// The payer held for this session's live, single-turn copy. If the export
    /// names a turn, the copy must already have confirmed that same turn.
    pub(crate) fn copy_payer(
        &self,
        owner: &CodexSessionRecord,
        thread_id: &str,
        turn_id: Option<&str>,
    ) -> Option<ProviderAccountId> {
        let questions = self.lock();
        let question = questions.get(thread_id)?;
        if question.session_id != owner.session_id
            || !Arc::ptr_eq(&question.service, &owner.service)
            || !question.service.registered_on(&owner.inbound, thread_id)
            || turn_id.is_some_and(|turn| question.turn_id.as_deref() != Some(turn))
        {
            return None;
        }
        Some(question.provider_account_id.clone())
    }
}

impl CopyTurn {
    /// Whether `turn` completed.
    pub(crate) fn is_completed(turn: Option<&Self>) -> bool {
        turn.is_some_and(|turn| {
            turn.status.as_deref().and_then(CodexTurnStatus::read)
                == Some(CodexTurnStatus::Completed)
        })
    }
}

impl CopyTurnMeter {
    /// The meter of `thread_id`, its readings at `model`, none where no model is known, and the
    /// tier `declared_tier` declared.
    pub(crate) fn new(
        thread_id: String,
        model: Option<&str>,
        declared_tier: Option<&ProviderOutputSpeedState>,
    ) -> Self {
        let accountant = UsageDeltaAccountant::new(DESCRIPTOR.provider_id());
        // A blank model is no model id, so the facts name none where no model is known.
        let request = compose_codex_request_facts(
            model.unwrap_or_default(),
            declared_tier.map(|tier| tier.declared.as_str()),
        );
        Self {
            thread_id,
            request,
            accountant,
        }
    }

    /// Reads one frame of the turn, each usage reading metered on the turn's thread as the
    /// stream's sighting of its request, whose export twin the copy's filing takes too, and each
    /// billed hosted web search charged at the turn's facts.
    pub(crate) fn read_frame(&mut self, method: &str, params: &RawValue) -> CopyFrameReading {
        if let Some(search) = CodexWebSearch::read(method, params)
            .filter(|search| search.thread_id() == self.thread_id)
        {
            return CopyFrameReading::Usage(Box::new(
                search.meter(UsageSightingSource::Stream, self.request.clone()),
            ));
        }
        match method {
            ITEM_COMPLETED_METHOD => read_codex_object::<CopyFrame>(params.get())
                .and_then(|frame| frame.item)
                .filter(|item| {
                    item.item_type.as_deref() == Some(AGENT_MESSAGE_ITEM_TYPE)
                        && item.phase.as_deref() != Some("commentary")
                })
                .and_then(|item| item.text)
                .filter(|text| !text.is_empty())
                .map_or(CopyFrameReading::Other, CopyFrameReading::Reply),
            THREAD_TOKEN_USAGE_UPDATED_METHOD => read_codex_token_usage(params)
                .and_then(|reading| self.meter_reading(reading))
                .map_or(CopyFrameReading::Other, |mut delta| {
                    delta.sighting = compose_codex_sighting(
                        UsageSightingSource::Stream,
                        &delta.thread_id,
                        &delta.axis_deltas,
                        None,
                    );
                    CopyFrameReading::Usage(Box::new(delta))
                }),
            TURN_COMPLETED_METHOD => CopyFrameReading::Ended(
                read_codex_object::<CopyFrame>(params.get()).and_then(|frame| frame.turn),
            ),
            _ => CopyFrameReading::Other,
        }
    }

    /// Meters `counts` as one cumulative reading on the turn's thread, naming no turn, stamped with
    /// the turn's facts; `None` for counts that have not grown.
    pub(crate) fn meter(&mut self, counts: UsageAxisCounts) -> Option<MeteredUsageDelta> {
        let reading = CumulativeUsageReading {
            thread_id: self.thread_id.clone(),
            named_turn_id: None,
            cumulative: counts,
            declared_per_turn: None,
            request: UsageRequestFacts::default(),
        };
        self.meter_reading(reading)
    }

    // Meters one cumulative reading stamped with the turn's facts, the first basing the thread;
    // `None` for a reading that has not grown, or one of another thread.
    fn meter_reading(&mut self, mut reading: CumulativeUsageReading) -> Option<MeteredUsageDelta> {
        if reading.thread_id == self.thread_id && !self.accountant.has_thread(&self.thread_id) {
            self.accountant
                .establish_thread(self.thread_id.clone(), first_reading_base(&reading));
        }
        reading.request = self.request.clone();
        self.accountant.meter_reading(reading)
    }
}

impl SessionUsageFiling {
    /// Records `delta` as the session's own, counted toward no run, and prices it, its region read
    /// on `service` for `folder`; a refused record or region read is reported under the account.
    /// With no usage record registered it goes nowhere and reads no region. Boxed, so a future
    /// that holds a filing does not nest the live pricing's whole type.
    pub(crate) fn file<'filing>(
        &'filing mut self,
        delta: MeteredUsageDelta,
        service: &'filing CodexService,
        folder: &'filing Path,
    ) -> BoxFuture<'filing, ()> {
        async move { self.file_now(delta, service, folder).await }.boxed()
    }

    async fn file_now(&mut self, delta: MeteredUsageDelta, service: &CodexService, folder: &Path) {
        let Some(sink) = self.usage.port() else {
            return;
        };
        let metered = MeteredUsage {
            session_id: self.session_id,
            binding_id: Some(self.binding_id.clone()),
            owner: MeteredUsageOwner::Session,
            delta,
            provider_account_id: Some(self.provider_account_id.clone()),
        };
        let (provider_account_id, session_id) = (&self.provider_account_id, self.session_id);
        let report = |error: Box<dyn Error + Send + Sync>| {
            CodexTransportDiagnostic::PortDeliveryFailed {
                provider_account_id: Some(provider_account_id.clone()),
                port: CodexDeliveryPort::Usage,
                session_id: Some(session_id),
                error,
            }
            .report();
        };
        self.pricing
            .record(
                &**sink,
                vec![metered],
                provider_account_id,
                service,
                folder,
                &report,
            )
            .await;
    }
}

impl CopyTurnFailure {
    /// The failure of a turn Codex ended with `error`, holding that error's words.
    pub(crate) fn of(error: Option<&Value>) -> Self {
        let words = error
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .filter(|words| !words.trim().is_empty());
        Self(words.map(scrub_credentials))
    }

    /// Codex's own words for the failure, `None` where it gave none.
    pub(crate) fn provider_words(&self) -> Option<String> {
        self.0.clone()
    }
}

// The base a copy's first reading meters against: its total less the request it declares, the
// figures a fork restored; zero where it declares none, as a reading with no `last` restores none.
fn first_reading_base(reading: &CumulativeUsageReading) -> ThreadBaseEstablishment {
    let Some(declared) = &reading.declared_per_turn else {
        return ThreadBaseEstablishment::Fresh;
    };
    let total = &reading.cumulative;
    let restored = |total: Option<u64>, request: Option<u64>| {
        total
            .zip(request)
            .map(|(total, request)| total.saturating_sub(request))
    };
    ThreadBaseEstablishment::Resume {
        prior_emitted_cumulative: UsageAxisCounts {
            input: restored(total.input, declared.input),
            cached_input: restored(total.cached_input, declared.cached_input),
            cache_write_input: restored(total.cache_write_input, declared.cache_write_input),
            output: restored(total.output, declared.output),
            reasoning_output: restored(total.reasoning_output, declared.reasoning_output),
            total: restored(total.total, declared.total),
        },
    }
}
