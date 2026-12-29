//! Each registered helper keeps only its own turn's context. These observations
//! file directly on the captured binding, never on the session's context meter.

use std::collections::HashMap;

use sidekicks_contracts::context_window::ContextWindowSource;
use sidekicks_contracts::event::usage::{
    ContextRequest, SessionContextCompactedPayload, UsageContextWindowUpdatedPayload,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_provider::usage_delta_accountant::{CumulativeUsageReading, WindowTelemetry};

use crate::DESCRIPTOR;
use crate::app_server_protocol::{ITEM_STARTED_METHOD, THREAD_TOKEN_USAGE_UPDATED_METHOD};
use crate::delivery::frames::CodexFrameDelivery;
use crate::delivery::memory::CodexDeliveryMemory;
use crate::delivery::rows::CodexRow;
use crate::notification_routing::{CodexContextWindowReading, CodexUsageOwner};
use crate::session::state::CodexSessionRecord;

/// The latest admitted turn per child thread.
#[derive(Default)]
pub(crate) struct ChildContexts(HashMap<String, ChildTurn>);

struct ChildTurn {
    turn: String,
    run_id: RunId,
    latest: Option<UsageContextWindowUpdatedPayload>,
    open: Option<String>,
    held: Option<UsageContextWindowUpdatedPayload>,
}

impl ChildContexts {
    /// A retired helper cannot supply evidence for a later registration.
    pub(crate) fn forget(&mut self, thread: &str) {
        self.0.remove(thread);
    }

    /// An interrupted item cannot complete a later turn.
    pub(crate) fn finish_turn(&mut self, thread: &str, turn: &str) {
        if let Some(child) = self.0.get_mut(thread).filter(|child| child.turn == turn) {
            child.open = None;
            child.held = None;
        }
    }
}

impl CodexDeliveryMemory {
    fn child_context(&mut self, thread: &str, turn: &str, run_id: RunId) -> &mut ChildTurn {
        if self
            .child_contexts
            .0
            .get(thread)
            .is_none_or(|child| child.turn != turn || child.run_id != run_id)
        {
            self.child_contexts.0.insert(
                thread.to_owned(),
                ChildTurn {
                    turn: turn.to_owned(),
                    run_id,
                    latest: None,
                    open: None,
                    held: None,
                },
            );
        }
        self.child_contexts
            .0
            .get_mut(thread)
            .expect("inserted the observed child turn")
    }
}

impl CodexFrameDelivery {
    /// A usage report carries a snapshot even when no billable counter advanced.
    pub(crate) async fn deliver_child_window(
        &self,
        record: &mut CodexSessionRecord,
        usage: &CumulativeUsageReading,
        window: Option<CodexContextWindowReading>,
    ) {
        let (Some(turn), Some(counts)) = (usage.named_turn_id.as_deref(), usage.declared_per_turn)
        else {
            return;
        };
        let CodexUsageOwner::Helper {
            run_id,
            subagent_id,
            binding_id,
            ..
        } = CodexUsageOwner::read(record, &usage.thread_id, Some(turn), true)
        else {
            return;
        };
        let window_used_tokens = counts.total.and_then(SafeInt::new);
        let (window_max_tokens, exceeded) = match window.map(|reading| reading.window) {
            Some(WindowTelemetry::Counted {
                window_max_tokens,
                exceeded,
                ..
            }) if window_used_tokens.is_some() => (SafeInt::new(window_max_tokens), exceeded),
            _ => (None, false),
        };
        let request = ContextRequest::from(counts);
        let last_request = (request != ContextRequest::default()).then_some(request);
        if window_used_tokens.is_none() && last_request.is_none() {
            return;
        }
        let mut reading = UsageContextWindowUpdatedPayload {
            session_id: record.session_id,
            run_id: Some(run_id),
            window_used_tokens,
            window_max_tokens,
            window_source: ContextWindowSource::ProviderReported,
            exceeded,
            last_request,
            is_compacting: false,
            model_id: usage.request.model_id.clone(),
            subagent_id: Some(subagent_id),
            source_epoch: None,
            source_position: None,
        };
        let child = record
            .delivery
            .child_context(&usage.thread_id, turn, run_id);
        if child.open.is_some() {
            // Codex recomputes the installed history's total before completing the
            // item. This estimate has no request breakdown. An ordinary usage
            // report while the old history is being reduced is not a post count.
            if counts.total.is_some()
                && counts.input == Some(0)
                && counts.output == Some(0)
                && [
                    counts.cached_input,
                    counts.cache_write_input,
                    counts.reasoning_output,
                ]
                .into_iter()
                .flatten()
                .all(|value| value == 0)
            {
                reading.last_request = None;
                child.held = Some(reading);
            }
            return;
        }
        if child.latest.as_ref() == Some(&reading) {
            return;
        }
        child.latest = Some(reading.clone());
        let row = LateAppendableRow::UsageContextWindowUpdated(reading);
        self.send(
            record,
            CodexRow::Late(row).into_inbound(binding_id, None, None),
            THREAD_TOKEN_USAGE_UPDATED_METHOD,
        )
        .await;
    }

    pub(super) async fn child_compaction(
        &self,
        record: &mut CodexSessionRecord,
        thread: &str,
        turn: &str,
        id: String,
        method: &str,
    ) {
        let CodexUsageOwner::Helper {
            run_id,
            subagent_id,
            binding_id,
            ..
        } = CodexUsageOwner::read(record, thread, Some(turn), true)
        else {
            return;
        };
        if method == ITEM_STARTED_METHOD
            && !record.delivery.child_run_by_thread_id.contains_key(thread)
        {
            return;
        }
        if record
            .delivery
            .compaction_occurrences
            .completed(thread, turn, run_id, &id)
        {
            return;
        }
        let child = record.delivery.child_context(thread, turn, run_id);
        if method == ITEM_STARTED_METHOD {
            if child.open.is_some() {
                return;
            }
            child.open = Some(id);
            let prior = child.latest.clone();
            if record.delivery.imported_compaction(thread, turn, run_id) {
                return;
            }
            let mut reading = prior.unwrap_or(UsageContextWindowUpdatedPayload {
                session_id: record.session_id,
                run_id: Some(run_id),
                window_used_tokens: None,
                window_max_tokens: None,
                window_source: ContextWindowSource::ProviderReported,
                exceeded: false,
                last_request: None,
                is_compacting: true,
                model_id: None,
                subagent_id: Some(subagent_id),
                source_epoch: None,
                source_position: None,
            });
            reading.is_compacting = true;
            let row = LateAppendableRow::UsageContextWindowUpdated(reading);
            self.send(
                record,
                CodexRow::Late(row).into_inbound(binding_id, None, None),
                method,
            )
            .await;
            return;
        }
        if child.open.as_ref().is_some_and(|open| *open != id) {
            return;
        }
        let prior = child
            .open
            .take()
            .and_then(|_| child.latest.as_ref()?.window_used_tokens);
        let reading = child.held.take();
        child.latest.clone_from(&reading);
        if let Some(occurrence) = record
            .delivery
            .complete_compaction(thread, turn, run_id, id)
        {
            let payload = SessionContextCompactedPayload {
                session_id: record.session_id,
                run_id: Some(run_id),
                provider: DESCRIPTOR.provider_id(),
                provider_occurrence: Some(occurrence),
                pre_compaction_tokens: prior,
                post_compaction_tokens: reading
                    .as_ref()
                    .and_then(|window| window.window_used_tokens),
                trigger: None,
                duration_ms: None,
                summary: None,
                source_epoch: None,
                source_position: None,
            };
            let row = LateAppendableRow::SessionContextCompacted(payload);
            self.send(
                record,
                CodexRow::Late(row).into_inbound(binding_id.clone(), None, None),
                method,
            )
            .await;
        }
        if let Some(reading) = reading {
            let row = LateAppendableRow::UsageContextWindowUpdated(reading);
            self.send(
                record,
                CodexRow::Late(row).into_inbound(binding_id, None, None),
                method,
            )
            .await;
        }
    }
}
