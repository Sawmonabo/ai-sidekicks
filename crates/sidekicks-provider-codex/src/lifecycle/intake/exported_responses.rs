//! Each handover keeps its original payer and session, even if processed after
//! release. An exact run binding takes precedence over the session's current turn.
//! The session recorder commits each batch with its sightings and region together.

use std::collections::VecDeque;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::queued::{RunSettingSource, RunSettingSources};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::bounded_queue::remember;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner, UsageSink};
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery, RunMarker};

use crate::lifecycle::intake::CodexSessionIntake;
use crate::lifecycle::intake::routed_frames::attribute_codex_usage;
use crate::notification_routing::CodexUsageOwner;
use crate::pricing::compose_billing_turn;
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::placement::{KEPT_RESPONSES, refuse_response};

// The export and stream share a thread and six token counts, but no request
// id. Never use the thread's newest run for an unnamed response. Repeated
// keys cannot distinguish invocations, so discard both sides on ambiguity.
#[derive(Default)]
pub(super) struct HelperRequests(VecDeque<Observation>);

struct Observation {
    key: String,
    payer: ProviderAccountId,
    evidence: Option<Evidence>,
}

enum Evidence {
    Stream {
        turn: String,
        owner: MeteredUsageOwner,
        binding: RuntimeBindingId,
    },
    Export {
        turn: Option<String>,
        report: Report,
    },
}

struct Report {
    model: Option<ProviderToken>,
    effort: Option<ProviderToken>,
    rollout: bool,
}

impl HelperRequests {
    fn pair(
        &mut self,
        reading: &MeteredUsage,
        observe: impl FnOnce() -> Evidence,
    ) -> Option<Evidence> {
        let key = reading.delta.sighting.as_ref()?.match_key.as_str();
        let payer = reading.provider_account_id.as_ref()?;
        if let Some(prior) = self
            .0
            .iter_mut()
            .find(|entry| entry.key == key && &entry.payer == payer)
        {
            return prior.evidence.take();
        }
        remember(
            &mut self.0,
            Observation {
                key: key.to_owned(),
                payer: payer.clone(),
                evidence: Some(observe()),
            },
            KEPT_RESPONSES,
        );
        None
    }
}

impl CodexSessionIntake {
    /// Price one handover, retaining the payer on each individual response.
    pub(super) async fn price_exported_responses(&mut self, hand_over: Vec<CodexExportedResponse>) {
        let sink = self.parts.ports.usage.port().map(Arc::clone);
        let mut usage = Vec::with_capacity(hand_over.len());
        for mut exported in hand_over {
            // A live copy holds its own payer. Only a direct delivery on its
            // registered thread can use it, even if filing later fails.
            if exported.response.provider_account_id.is_none()
                && exported.placed.is_none()
                && let Some(record) = &self.record
            {
                exported.response.provider_account_id = self.parts.side_questions.copy_payer(
                    record,
                    &exported.response.conversation_id,
                    exported.response.turn_id.as_deref(),
                );
            }
            if exported.response.provider_account_id.is_none() {
                refuse_response(&exported.response, "its payer could not be verified");
                continue;
            }
            let retained = self.record.is_none()
                || matches!(
                    exported.placed,
                    Some(
                        CodexOffStreamPlacement::OnTurn { .. } | CodexOffStreamPlacement::Released
                    )
                );
            let priced = match &sink {
                Some(sink) if !retained => {
                    read_rollout_filing(&**sink, self.session_id, &mut exported).await
                }
                _ => true,
            };
            let needs_helper = self.record.as_ref().is_some_and(|record| {
                if exported.placed.is_none() {
                    self.routing
                        .needs_helper_match(record, exported.owner_thread())
                } else {
                    self.routing.is_helper_thread(exported.owner_thread())
                }
            });
            let metered = if retained || !priced {
                exported.retained(self.session_id)
            } else {
                self.meter_exported_response(&exported, needs_helper)
            };
            if let Some(mut metered) = metered {
                exported.response.log_read_for_price();
                self.observe_helper_response(&exported, &mut metered, needs_helper)
                    .await;
                usage.push(metered);
            }
        }
        self.record_usage(usage).await;
    }

    /// Remember only named, metered intervals on a verified helper run.
    pub(super) async fn observe_helper_stream(&mut self, reading: &MeteredUsage) {
        let (MeteredUsageOwner::HelperRun { subagent_id, .. }, Some(turn), Some(binding)) = (
            &reading.owner,
            &reading.delta.attributed_turn_id,
            &reading.binding_id,
        ) else {
            return;
        };
        if reading.delta.request.web_search_requests.is_some()
            || reading.delta.thread_id != subagent_id.as_str()
        {
            return;
        }
        let observed = || Evidence::Stream {
            turn: turn.clone(),
            owner: reading.owner.clone(),
            binding: binding.clone(),
        };
        if let Some(Evidence::Export {
            turn: expected,
            report,
        }) = self.helper_requests.pair(reading, observed)
            && expected.as_ref().is_none_or(|id| id == turn)
        {
            self.report_helper_request(reading, report).await;
        }
    }

    async fn observe_helper_response(
        &mut self,
        exported: &CodexExportedResponse,
        metered: &mut MeteredUsage,
        needs_helper: bool,
    ) {
        let response = &exported.response;
        let report = || Report {
            model: response
                .request_model
                .then(|| ProviderToken::new(response.model_id.as_str().to_owned()).ok())
                .flatten(),
            effort: response.effort.clone(),
            rollout: exported.rollout.is_some(),
        };
        if response.turn_id.is_some()
            && matches!(metered.owner, MeteredUsageOwner::HelperRun { .. })
        {
            self.report_helper_request(metered, report()).await;
        } else if needs_helper && exported.rollout.is_none() && exported.placed.is_none() {
            // An export seen first is session spend until its stream sighting
            // counts that same charge toward the named run.
            metered.owner = MeteredUsageOwner::Session;
            metered.binding_id = None;
            metered.delta.attributed_turn_id = None;
            if let Some(Evidence::Stream {
                turn,
                owner,
                binding,
            }) = self.helper_requests.pair(metered, || Evidence::Export {
                turn: response.turn_id.clone(),
                report: report(),
            }) && response.turn_id.as_ref().is_none_or(|id| id == &turn)
            {
                metered.owner = owner;
                metered.binding_id = Some(binding);
                metered.delta.billing_turn =
                    compose_billing_turn(&response.conversation_id, Some(&turn));
                metered.delta.attributed_turn_id = Some(turn);
                self.report_helper_request(metered, report()).await;
            }
        }
    }

    async fn report_helper_request(&self, metered: &MeteredUsage, report: Report) {
        let (
            Some(record),
            Some(binding_id),
            MeteredUsageOwner::HelperRun {
                run_id,
                subagent_id,
            },
        ) = (&self.record, &metered.binding_id, &metered.owner)
        else {
            return;
        };
        if metered.delta.thread_id != subagent_id.as_str()
            || metered.provider_account_id.as_ref() != Some(&record.provider_account_id)
            || (report.model.is_none() && report.effort.is_none())
        {
            return;
        }
        let effort_source = if report.rollout {
            RunSettingSource::Configured
        } else {
            RunSettingSource::Execution
        };
        let delivery = InboundDelivery::RunMarker {
            binding: DeliveryBinding {
                binding_id: binding_id.clone(),
                operation: None,
            },
            marker: RunMarker::EffortReported {
                run_id: *run_id,
                setting_sources: RunSettingSources {
                    model: report.model.as_ref().map(|_| RunSettingSource::Execution),
                    effort: report.effort.as_ref().map(|_| effort_source),
                },
                model_id: report.model,
                effort: report.effort,
            },
        };
        self.parts
            .delivery
            .send(
                record,
                delivery,
                if report.rollout {
                    "token_usage_record"
                } else {
                    "response.completed"
                },
            )
            .await;
    }

    fn meter_exported_response(
        &self,
        exported: &CodexExportedResponse,
        needs_helper: bool,
    ) -> Option<MeteredUsage> {
        let response = &exported.response;
        let record = self.record.as_ref()?;
        let account = response.provider_account_id.clone()?;
        // A placement chooses the filing run only. A helper keeps its own billing turn.
        let turn_id = match &exported.placed {
            _ if exported.rollout.is_some() => None,
            Some(CodexOffStreamPlacement::OnTurn { turn_id, .. }) => Some(turn_id.clone()),
            Some(CodexOffStreamPlacement::BelowThread { session_thread, .. }) => self
                .thread_turns
                .live_turn(session_thread)
                .map(str::to_owned),
            Some(CodexOffStreamPlacement::Released) => None,
            None => self
                .thread_turns
                .live_turn(&response.conversation_id)
                .map(str::to_owned),
        };
        let delta = exported.meter(turn_id);
        let filing_run = exported
            .rollout
            .as_ref()
            .and_then(|rollout| rollout.filing_run);
        let mut usage = attribute_codex_usage(
            &Self::routed_frames_intake(&self.parts),
            record,
            CodexUsageOwner::read(
                record,
                exported.owner_thread(),
                response
                    .turn_id
                    .as_deref()
                    .filter(|_| exported.owner_thread() == response.conversation_id),
                needs_helper,
            ),
            delta,
            filing_run,
            account,
        );
        // A live side question's copy's spend is the session's own beside its runs.
        if record
            .service
            .is_side_question_thread(&response.conversation_id)
            || (exported.rollout.is_some()
                && filing_run.is_none()
                && usage.owner == MeteredUsageOwner::Run)
        {
            usage.owner = MeteredUsageOwner::Session;
        }
        Some(usage)
    }
}

// Reads what `exported` is filed on where its rollout file stated it, answering whether it is to
// be priced on `session_id`: the run of the session's stored rows at its record's time, and for a
// spawned helper's the thread tier those rows carry then, the standard rates where none carries
// one. One whose record cannot be read for is logged and answers `false`, for its caller to
// file as session spend; any other answers at once.
async fn read_rollout_filing(
    sink: &dyn UsageSink,
    session_id: SessionId,
    exported: &mut CodexExportedResponse,
) -> bool {
    let Some(rollout) = &mut exported.rollout else {
        return true;
    };
    let response = &mut exported.response;
    let at = i64::try_from(response.observed_at_ms)
        .ok()
        .and_then(|at_ms| jiff::Timestamp::from_millisecond(at_ms).ok())
        .and_then(WireInstant::from_timestamp);
    let Some(at) = at else {
        tracing::warn!(
            conversation_id = response.conversation_id.as_str(),
            "a codex rollout response's time does not read; it is filed as session spend"
        );
        return false;
    };
    match sink.read_run_at(session_id, at.clone()).await {
        Ok(filing_run) => rollout.filing_run = filing_run,
        Err(error) => {
            tracing::warn!(
                error = &*error as &(dyn std::error::Error + 'static),
                "the run a codex rollout response ran in could not be read; it is filed as session spend"
            );
            return false;
        }
    }
    if !rollout.is_root_tier {
        return true;
    }
    match sink.read_thread_speed_at(session_id, at).await {
        Ok(thread_speed) => {
            if thread_speed.is_none() {
                tracing::info!(
                    conversation_id = response.conversation_id.as_str(),
                    "a codex helper's rollout response is priced at the standard rates: no \
                     stored row of its session carries a thread tier at its time"
                );
            }
            response.service_tier = thread_speed.and_then(BoundedText::new);
            true
        }
        Err(error) => {
            tracing::warn!(
                error = &*error as &(dyn std::error::Error + 'static),
                "a codex helper's root thread tier could not be read; its response is filed as session spend"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests;
