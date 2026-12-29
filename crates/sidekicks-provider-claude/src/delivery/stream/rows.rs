//! The stream's hand-offs to the run engine: rows through the reorder buffer, streamed pieces as
//! rows of their block, a row or marker of the lead's run, and each delivery with the frame kind it
//! came from.

use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::events::{
    ProviderWarningSource, SessionNotice, SessionNoticePostedPayload,
};
use sidekicks_contracts::session::events::SessionProviderStatusReportedPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::driver::reorder_buffer::ReorderBufferedEvent;
use sidekicks_provider::run::delivery::{
    InboundDelivery, InboundOutcome, LateAppendableRow, RunMarker,
};
use tokio::time::Instant;

use super::{ClaudeDeliveryStream, ClaudeSessionStream, bound};
use crate::DESCRIPTOR;
use crate::delivery::claude_delivery_origin;
use crate::delivery::run_readings::{ClaudeMessageKey, ClaudeRowDelivery};
use crate::delivery::streamed_blocks::ClaudeStreamedPiece;
use crate::delivery::system::{ClaudeProviderWords, reports_billed_checks};
use crate::run::routes::ClaudeBoundRun;

pub(super) fn provider_status(
    session: &ClaudeSessionStream,
    lead: &ClaudeBoundRun,
    status: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    detail: Option<ClaudeProviderWords>,
) -> LateAppendableRow {
    LateAppendableRow::SessionProviderStatusReported(SessionProviderStatusReportedPayload {
        session_id: session.session_id,
        run_id: Some(lead.run_id),
        provider: DESCRIPTOR.provider_id(),
        status,
        detail,
        source_epoch: None,
        source_position: None,
    })
}

impl ClaudeDeliveryStream {
    // Admits rows through the reorder buffer and sends what it releases.
    pub(super) async fn admit_rows(
        &self,
        session: &ClaudeSessionStream,
        rows: Vec<ReorderBufferedEvent<ClaudeRowDelivery>>,
        wire: &str,
    ) {
        for row in rows {
            let released = session.lock().buffer.admit(row, Instant::now());
            self.send_rows(session, released, Some(wire)).await;
        }
    }

    // Sends streamed pieces as rows of the block they were streamed in.
    pub(super) async fn send_pieces(
        &self,
        session: &ClaudeSessionStream,
        binding_id: &RuntimeBindingId,
        pieces: Vec<ClaudeStreamedPiece>,
    ) {
        let rows = pieces
            .into_iter()
            .map(|piece| {
                ClaudeRowDelivery::of_message(
                    binding_id,
                    piece.row,
                    Some(ClaudeMessageKey::Block(piece.block_key)),
                )
            })
            .collect();
        self.admit_rows(session, rows, "stream_event").await;
    }

    // Sends rows the buffer released, keeping the event each row of a message or block was
    // written as.
    pub(super) async fn send_rows(
        &self,
        session: &ClaudeSessionStream,
        rows: Vec<ClaudeRowDelivery>,
        wire: Option<&str>,
    ) {
        for row in rows {
            let ClaudeRowDelivery {
                binding_id,
                operation,
                row,
                body,
                message_key,
            } = row;
            let outcome = self
                .send(
                    session,
                    row.into_inbound(binding_id, operation.as_ref(), body),
                    wire,
                )
                .await;
            if let (Some(key), Some(event_id)) = (
                message_key,
                outcome.as_ref().and_then(InboundOutcome::event_id),
            ) {
                session
                    .lock()
                    .event_ids_by_message_key
                    .entry(key)
                    .or_default()
                    .push(event_id.clone());
            }
        }
    }

    pub(super) async fn send_row(
        &self,
        session: &ClaudeSessionStream,
        lead: &ClaudeBoundRun,
        row: LateAppendableRow,
        wire: &str,
    ) {
        let delivery = InboundDelivery::SessionRow {
            binding: bound(lead),
            row,
            content: None,
        };
        self.send(session, delivery, Some(wire)).await;
    }

    pub(super) async fn send_marker(
        &self,
        session: &ClaudeSessionStream,
        lead: &ClaudeBoundRun,
        marker: RunMarker,
        wire: Option<&str>,
    ) {
        let delivery = InboundDelivery::RunMarker {
            binding: bound(lead),
            marker,
        };
        self.send(session, delivery, wire).await;
    }

    // Preserve the provider's own words even when a warning also changes cost reporting.
    pub(super) async fn send_warning(
        &self,
        session: &ClaudeSessionStream,
        text: ClaudeProviderWords,
        frame_kind: &str,
    ) -> bool {
        let billed = reports_billed_checks(&text);
        let notice = SessionNoticePostedPayload::Notice(SessionNotice::ProviderWarning {
            session_id: session.session_id,
            source: ProviderWarningSource::Warning,
            text: Some(text),
            details: None,
        });
        let posted = self
            .send(
                session,
                InboundDelivery::SessionNotice {
                    session_id: session.session_id,
                    notice,
                },
                Some(frame_kind),
            )
            .await;
        billed && matches!(posted, Some(InboundOutcome::Appended { .. }))
    }

    /// This report can follow the process's final result. It changes only the
    /// original session's receipt and carries no payment amount or payer.
    pub(crate) async fn report_unpriced_checks(&self, session_id: SessionId) -> bool {
        let notice = SessionNoticePostedPayload::Notice(SessionNotice::UnpricedPermissionChecks {
            session_id,
        });
        let outcome = dispatch_delivery(
            &*self.dependencies.dispatch,
            claude_delivery_origin(None, None),
            InboundDelivery::SessionNotice { session_id, notice },
        )
        .await;
        matches!(outcome, Some(InboundOutcome::Appended { .. }))
    }

    // Hands one delivery to the run engine and waits for its outcome.
    pub(super) async fn send(
        &self,
        session: &ClaudeSessionStream,
        delivery: InboundDelivery<'_>,
        wire: Option<&str>,
    ) -> Option<InboundOutcome> {
        let origin = claude_delivery_origin(Some(session.provider_account_id()), wire);
        dispatch_delivery(&*self.dependencies.dispatch, origin, delivery).await
    }
}
