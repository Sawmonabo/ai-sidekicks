//! The reviewer's frames: on a helper's thread on its child run, a turn-wide flag about its
//! `subagent.started` row; on the session's own thread on its turn's run, about the turn's start.
//! One no run owns is reported. A block goes to the approval service, and one on a helper's thread
//! may be allowed once only when a read of its conversation says Codex takes direct input to it:
//! a multi-agent v2 helper's is refused there, and a read that fails grants no allow.

use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::record_reading::ReorderItemId;
use sidekicks_provider::driver::reorder_buffer::{ReorderBufferedEvent, ReorderPairingRole};
use sidekicks_provider::port::reviewer_denial::{OpeningDelivery, ProviderReviewerDenial};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{DeliveryBinding, InboundDelivery};

use crate::app_server_protocol::{
    GUARDIAN_WARNING_METHOD, ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD,
    ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD,
};
use crate::delivery::children::{ChildRunLookup, read_codex_helper_thread};
use crate::delivery::frames::{CodexFrameDelivery, report_unattributed};
use crate::delivery::reviewer::{
    CodexReviewFlag, complete_codex_review, hold_guardian_warning, require_codex_review,
};
use crate::delivery::rows::CodexRowRun;
use crate::session::state::CodexSessionRecord;
use crate::telemetry::placement::join::CodexReviewWindow;
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

impl CodexFrameDelivery {
    pub(super) async fn deliver_reviewer_frame(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
    ) {
        let thread_id = read_non_empty_string(members, "threadId");
        let turn_id = read_non_empty_string(members, "turnId");
        let (run, about_event_id) = if thread_id == Some(record.thread_id.as_str()) {
            let turn_run = turn_id.and_then(|turn_id| self.turn_run_for(record, turn_id));
            if turn_run.is_none() && method != GUARDIAN_WARNING_METHOD {
                report_unattributed(record, method, turn_id);
            }
            let about_event_id = turn_id
                .and_then(|turn_id| record.delivery.started_turn_by_turn_id.get(turn_id))
                .map(|started| started.event_id.clone());
            (turn_run.map(|turn_run| turn_run.row_run()), about_event_id)
        } else {
            // A thread that is neither the session's own nor a live helper's has no run to own
            // it; a helper whose start was refused is bound to its ended run, which absorbs it.
            match thread_id.map(|thread_id| record.child_run_on(thread_id)) {
                Some(ChildRunLookup::Bound {
                    run,
                    start_row_event_id,
                }) => (Some(run), start_row_event_id),
                Some(ChildRunLookup::Unstarted) => return,
                Some(ChildRunLookup::NotAHelper) | None => {
                    report_unattributed(record, method, turn_id);
                    return;
                }
            }
        };
        self.deliver_review(record, method, members, run, about_event_id)
            .await;
    }

    /// Writes a reviewer flag about the event it points at; one whose event was never written gets
    /// no flag, and that is reported.
    pub(in crate::delivery) async fn send_review_flag(
        &self,
        record: &CodexSessionRecord,
        flag: CodexReviewFlag,
    ) {
        let Some(row) = flag.row() else {
            report_unattributed(record, flag.method, flag.turn_id.as_deref());
            return;
        };
        let delivery = InboundDelivery::UnstampedRow {
            binding: DeliveryBinding {
                binding_id: flag.run.binding_id.clone(),
                operation: None,
            },
            row,
        };
        self.send(record, delivery, flag.method).await;
    }

    async fn deliver_review(
        &self,
        record: &mut CodexSessionRecord,
        method: &str,
        members: &Map<String, Value>,
        run: Option<CodexRowRun>,
        about_event_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    ) {
        // A review's window, opened at its start and closed at its completion, which its
        // reviewer's off-stream requests are joined to.
        if matches!(
            method,
            ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD | ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD
        ) && let Some(window) = CodexReviewWindow::read(record.session_id, members)
        {
            let service = &record.service;
            service
                .dependencies()
                .exports
                .review_window(service.id(), window);
        }
        match method {
            ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD => {}
            GUARDIAN_WARNING_METHOD => hold_guardian_warning(&mut record.delivery, members),
            ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD => {
                let completion = complete_codex_review(&mut record.delivery, members, run.as_ref());
                if let Some(flag) = completion.flag {
                    self.send_review_flag(record, flag).await;
                }
                if let Some(denial) = completion.denial {
                    let helper_thread_id = read_non_empty_string(members, "threadId")
                        .filter(|&thread_id| thread_id != record.thread_id);
                    self.hand_over_block(record, denial, helper_thread_id).await;
                }
            }
            _ => {
                if let Some((run, turn_id)) = run.zip(read_non_empty_string(members, "turnId")) {
                    let flag = require_codex_review(about_event_id, turn_id, run);
                    self.send_review_flag(record, flag).await;
                }
            }
        }
    }

    // Hands a block to the approval service, reporting a record that could not be read or a
    // hand-off that failed; a block on `helper_thread_id`, a helper's thread, stays overridable
    // only when its conversation reads as taking direct input. Until the service registers, a
    // block stays Codex's own.
    async fn hand_over_block(
        &self,
        record: &mut CodexSessionRecord,
        denial: Result<ProviderReviewerDenial, serde_json::Error>,
        helper_thread_id: Option<&str>,
    ) {
        let Some(port) = self.dependencies.reviewer_denials.port() else {
            return;
        };
        let result = match denial {
            Ok(mut denial) => {
                if denial.is_overridable
                    && let Some(helper_thread_id) = helper_thread_id
                {
                    denial.is_overridable = read_codex_helper_thread(record, helper_thread_id)
                        .await
                        .is_some_and(|reading| reading.can_accept_direct_input);
                }
                port.take_denial(denial, OpeningDelivery::Sequential).await
            }
            Err(error) => Err(error.into()),
        };
        match result {
            Ok(None) => {}
            Err(error) => report_block_error(record, error),
            Ok(Some(denial)) => {
                // The same queue must deliver the opening. Share its timer and pairing limits.
                let released = record.delivery.pending_reviews.admit(
                    ReorderBufferedEvent {
                        tool_call_id: denial
                            .tool_call_id
                            .as_ref()
                            .map(|id| ReorderItemId::new(denial.run_id, id)),
                        pairing_role: ReorderPairingRole::Completion,
                        event: denial,
                    },
                    tokio::time::Instant::now(),
                );
                self.release_reviews(record, released).await;
            }
        }
    }

    // The opening committed, the run ended or the pairing buffer flushed. A missing row on
    // this last read is a failed attribution, never a new unlinked permission.
    pub(super) async fn release_reviews(
        &self,
        record: &CodexSessionRecord,
        reviews: Vec<ProviderReviewerDenial>,
    ) {
        let Some(port) = self.dependencies.reviewer_denials.port() else {
            return;
        };
        for review in reviews {
            match port.take_denial(review, OpeningDelivery::Sequential).await {
                Ok(None) => {}
                Ok(Some(_)) => {
                    report_block_error(record, "The reviewed tool call never opened.".into())
                }
                Err(error) => report_block_error(record, error),
            }
        }
    }
}

fn report_block_error(
    record: &CodexSessionRecord,
    error: Box<dyn std::error::Error + Send + Sync>,
) {
    CodexTransportDiagnostic::PortDeliveryFailed {
        provider_account_id: Some(record.provider_account_id.clone()),
        port: CodexDeliveryPort::ReviewerDenial,
        session_id: Some(record.session_id),
        error,
    }
    .report();
}
