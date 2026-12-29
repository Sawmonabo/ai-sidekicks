//! A released batch can contain several turns of the same helper. Capture the
//! run and binding while metering, before the next notification can retire them.

use serde_json::Value;
use sidekicks_contracts::event::usage::UsageSightingSource;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::thread_frame_router::ThreadFrameRoute;
use sidekicks_provider::usage_delta_accountant::{
    CumulativeUsageReading, MeteredUsageDelta, UsageRequestFacts,
};

use super::{CodexRoutableFrame, CodexRoutedFrames, CodexSessionRouting, report};
use crate::app_server_protocol::THREAD_TOKEN_USAGE_UPDATED_METHOD;
use crate::session::state::CodexSessionRecord;
use crate::telemetry::sighting::compose_codex_sighting;
use crate::token_usage::read_codex_token_usage;
use crate::web_search::CodexWebSearch;

/// One token interval or billed search, with its route at the time of the reading.
pub(crate) struct CodexMeteredUsage {
    /// The measured amount and the native thread and turn.
    pub(crate) delta: MeteredUsageDelta,
    /// Who owned the request before any subsequent turn began.
    pub(crate) owner: CodexUsageOwner,
}

/// A helper's accounting identity can outlive its control route.
pub(crate) enum CodexUsageOwner {
    /// Use the session turn's ordinary filing rules.
    Lead,
    /// A helper with no matching run. Keep the spend off the lead and other turns.
    Unbound,
    /// A matched turn of a particular helper invocation.
    Helper {
        /// The conversation binding used for agent round limits.
        binding_id: RuntimeBindingId,
        /// The helper that owns the run.
        subagent_id: SubagentId,
        /// The exact invocation, including after this helper resumes.
        run_id: RunId,
        /// A round limit applies only while the invocation is live.
        turn_cap: Option<SafeInt<1>>,
    },
}

impl CodexUsageOwner {
    /// A late reading can still match the resting helper's admitted turn. Never
    /// substitute a new run on the same thread for a different named turn.
    pub(crate) fn read(
        record: &CodexSessionRecord,
        thread: &str,
        turn: Option<&str>,
        is_helper: bool,
    ) -> Self {
        let active = record.delivery.child_run_by_thread_id.get(thread);
        let Some(child) =
            active.or_else(|| record.delivery.resting_helper_by_thread_id.get(thread))
        else {
            return if is_helper { Self::Unbound } else { Self::Lead };
        };
        if turn.is_some() && child.hook_turn_id.as_deref() != turn {
            return Self::Unbound;
        }
        let Some(run_id) = child
            .bound
            .as_ref()
            .map(|bound| bound.child_run_id)
            .or_else(|| child.admission.as_ref().map(|admission| admission.run_id))
        else {
            return Self::Unbound;
        };
        Self::Helper {
            binding_id: child.binding_id.clone(),
            subagent_id: child.subagent_id.clone(),
            run_id,
            turn_cap: active.and_then(|helper| helper.turn_cap),
        }
    }
}

impl CodexMeteredUsage {
    fn capture(record: &CodexSessionRecord, delta: MeteredUsageDelta, is_helper: bool) -> Self {
        let owner = CodexUsageOwner::read(
            record,
            &delta.thread_id,
            delta.attributed_turn_id.as_deref(),
            is_helper,
        );
        Self { delta, owner }
    }
}

impl CodexSessionRouting {
    // Meters a usage frame and answers its reading; `None` for any other frame or no reading. A
    // reading that cannot be read is reported, since a silent drop is spend no receipt shows.
    pub(super) fn meter_usage_frame(
        &mut self,
        record: &CodexSessionRecord,
        frame: &CodexRoutableFrame,
        route: &ThreadFrameRoute,
        routed: &mut CodexRoutedFrames,
    ) -> Option<CumulativeUsageReading> {
        if frame.notification.method != THREAD_TOKEN_USAGE_UPDATED_METHOD {
            return None;
        }
        let Some(mut reading) = read_codex_token_usage(&frame.notification.params) else {
            report(
                record,
                DriverDiagnosticKind::UsageAxisReadingRejected,
                Some(THREAD_TOKEN_USAGE_UPDATED_METHOD),
                "the provider's token-usage notification carried no readable cumulative \
                 breakdown; nothing was metered for this reading",
                [("threadId", Value::from(frame.thread_id.clone()))],
            );
            return None;
        };
        let is_helper = matches!(route, ThreadFrameRoute::CarveOutUsage { .. });
        reading.request = Self::request_facts(
            record,
            &reading.thread_id,
            reading.named_turn_id.as_deref(),
            is_helper,
        );
        // Only a metered delta is a sighting, so a stale `last`, a replay or a full window's
        // synthetic reading leaves nothing an export or a rollout line could be matched to.
        if let Some(mut delta) = self.accountant.meter_reading(reading.clone()) {
            delta.sighting = compose_codex_sighting(
                UsageSightingSource::Stream,
                &delta.thread_id,
                &delta.axis_deltas,
                None,
            );
            routed
                .metered_usage
                .push(CodexMeteredUsage::capture(record, delta, is_helper));
        }
        Some(reading)
    }

    // Charges the billed hosted web search a completed item of a helper's conversation, where
    // `is_helper`, or of any other states, at the facts its conversation's usage is priced by.
    pub(super) fn meter_web_search(
        record: &CodexSessionRecord,
        frame: &CodexRoutableFrame,
        is_helper: bool,
        routed: &mut CodexRoutedFrames,
    ) {
        let Some(search) =
            CodexWebSearch::read(&frame.notification.method, &frame.notification.params)
        else {
            return;
        };
        let request = Self::request_facts(record, search.thread_id(), search.turn_id(), is_helper);
        let delta = search.meter(UsageSightingSource::Stream, request);
        routed
            .metered_usage
            .push(CodexMeteredUsage::capture(record, delta, is_helper));
    }

    // The facts a request on `thread_id` under `turn_id` is priced by: a helper's runs at the
    // thread's tier and names the model its spawn or its conversation's read named; any other runs
    // at its turn's sent tier and model, else the thread's, as for a turn the daemon started,
    // which keeps none.
    fn request_facts(
        record: &CodexSessionRecord,
        thread_id: &str,
        turn_id: Option<&str>,
        is_helper: bool,
    ) -> UsageRequestFacts {
        let input = turn_id
            .filter(|_| !is_helper)
            .and_then(|turn_id| record.turn_input_by_turn_id.get(turn_id));
        let thread_speed = record
            .declared_output_speed
            .as_ref()
            .map(|speed| speed.declared.as_str());
        let speed = input
            .and_then(|input| input.output_speed_for_turn.as_deref())
            .or_else(|| {
                let turn = turn_id.filter(|_| !is_helper)?;
                record
                    .delivery
                    .turn_opening_by_turn_id
                    .get(turn)?
                    .output_speed_for_turn
                    .as_deref()
            })
            .or(thread_speed);
        let model = if is_helper {
            record
                .delivery
                .helper_settings
                .get(thread_id)
                .and_then(|settings| {
                    settings
                        .rerouted
                        .as_ref()
                        .filter(|(turn, _)| Some(turn.as_str()) == turn_id)
                        .map(|(_, model)| model)
                        .or(settings.model.as_ref())
                })
        } else {
            Some(input.map_or(&record.thread_settings.model, |input| &input.model))
        };
        UsageRequestFacts {
            model_id: model.and_then(|model| FreeFormText::new(model.clone()).ok()),
            speed: speed.and_then(|speed| BoundedText::new(speed.to_owned())),
            thread_speed: thread_speed.and_then(|speed| BoundedText::new(speed.to_owned())),
            ..UsageRequestFacts::default()
        }
    }
}
