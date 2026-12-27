//! Each handover keeps its original payer and session, even if processed after
//! release. An exact run binding takes precedence over the session's current turn.
//! The session recorder commits each batch with its sightings and region together.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::port::usage_sink::{MeteredUsage, MeteredUsageOwner, UsageSink};

use crate::lifecycle::intake::CodexSessionIntake;
use crate::lifecycle::intake::routed_frames::attribute_codex_usage;
use crate::telemetry::exported_response::{CodexExportedResponse, CodexOffStreamPlacement};
use crate::telemetry::placement::refuse_response;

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
            let metered = if retained || !priced {
                exported.retained(self.session_id)
            } else {
                self.meter_exported_response(&exported)
            };
            if let Some(metered) = metered {
                exported.response.log_read_for_price();
                usage.push(metered);
            }
        }
        self.record_usage(usage).await;
    }

    fn meter_exported_response(&self, exported: &CodexExportedResponse) -> Option<MeteredUsage> {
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
            exported.owner_thread(),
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
