//! The live reading and its audit row share a single interpretation of Claude Code's refusal.
//! A model's known size can still support the slider. The row's counts always travel together.

use sidekicks_contracts::context_window::ContextWindowSource;
use sidekicks_contracts::event::usage::UsageContextWindowUpdatedPayload;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::inspector::{SessionContextReading, SessionContextUsage};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_std::mutex_lock::lock;

use super::ClaudeContextReadings;
use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeSessionStream;
use crate::session::state::LiveClaudeSession;

impl ClaudeContextReadings {
    /// File the refusal on its run. Only the current process can replace the session's reading.
    pub(crate) fn exceeded_window_row(
        &self,
        live: &LiveClaudeSession,
        stream: &ClaudeSessionStream,
        run_id: RunId,
    ) -> LateAppendableRow {
        let session_id = live.session_id;
        let mut reading = SessionContextReading {
            session_id,
            provider: DESCRIPTOR.provider_id(),
            window_tokens: None,
            compaction: None,
            usage: Some(SessionContextUsage::Exceeded {
                exceeded: True::default(),
                used_tokens: None,
                used_percent: None,
                breakdown: None,
            }),
            is_compacting: false,
        };
        let row = window_row(&reading, None, run_id);
        let Some(publisher) = self.publisher.port() else {
            return row;
        };
        let sessions = lock(&self.sessions);
        if stream.is_answering_other_conversation()
            || !self
                .streams
                .get(session_id)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), stream))
        {
            return row;
        }
        // An accepted model change clears the figures before the next reading arrives.
        // Reuse a prior range only if it belongs to this process and model.
        let settings = lock(&live.settings);
        reading.window_tokens = settings
            .compaction
            .figures
            .and_then(|figures| SafeInt::new(figures.window_tokens));
        if let Some(reads) = sessions.get(&session_id)
            && reads.process == live.process_identity
            && let Some(last) = &reads.last
            && settings.runs_model(&live.initialize, &last.requested_model)
            && last
                .model
                .as_deref()
                .is_none_or(|model| settings.runs_model(&live.initialize, model))
            && reading
                .window_tokens
                .is_none_or(|window| Some(window) == last.reading.window_tokens)
        {
            reading.window_tokens = last.reading.window_tokens;
            reading.compaction.clone_from(&last.reading.compaction);
            if let Some(bound) = &mut reading.compaction {
                // A refusal cannot open the range before the first usage report. An
                // accepted slider change can be newer than that report.
                if reads.is_waiting_for_reply || last.reading.usage.is_none() {
                    bound.bottom_stop_percent = None;
                }
                CompactionSetting::apply(settings.compaction.setting, bound);
            }
        }
        drop(settings);
        publisher.publish_context_reading(reading, None);
        row
    }
}

/// Only a measured reading supplies a pair of counts. A bare refusal always reports an overflow.
pub(super) fn window_row(
    reading: &SessionContextReading,
    model: Option<String>,
    run_id: RunId,
) -> LateAppendableRow {
    let (window_used_tokens, window_max_tokens, exceeded) = match &reading.usage {
        Some(SessionContextUsage::Exceeded { .. }) => (None, None, true),
        Some(SessionContextUsage::Measured { used_tokens, .. }) => {
            let max = reading
                .window_tokens
                .and_then(|size| SafeInt::<0>::new(size.get()));
            (
                max.map(|_| *used_tokens),
                max,
                max.is_some_and(|window| used_tokens.get() >= window.get()),
            )
        }
        None => (None, None, false),
    };
    LateAppendableRow::UsageContextWindowUpdated(UsageContextWindowUpdatedPayload {
        is_compacting: false,
        last_request: None,
        session_id: reading.session_id,
        run_id: Some(run_id),
        window_used_tokens,
        window_max_tokens,
        window_source: ContextWindowSource::ProviderReported,
        exceeded,
        model_id: model.and_then(|model| FreeFormText::new(model).ok()),
        subagent_id: None,
        source_epoch: None,
        source_position: None,
    })
}
