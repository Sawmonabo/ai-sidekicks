//! Supply delivery outcomes as context in a lead hook, without submitting a user message.

use std::error::Error;

use sidekicks_provider::driver::import::terminal::READ_PAGE_MAX_BYTES;
use sidekicks_provider::port::session_message_reading_publisher::{
    DeliveryBoundary, NoteReceipt, NoteSubmission,
};

use super::ClaudeDeliveryStream;
use crate::hooks::callbacks::write_claude_answer;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::arrivals::ClaudeArrivalSender;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::inbound::{ClaudeInboundRequestId, raw_answer};
use crate::session::transport::user_message::ClaudeWriteDelivery;

impl ClaudeDeliveryStream {
    /// Answer even if the store failed. Only the provider's exact echo consumes its notes.
    pub(crate) async fn answer_delivery_notes(
        &self,
        live: &LiveClaudeSession,
        request_id: ClaudeInboundRequestId,
        hook_event_name: &'static str,
        arrivals: &ClaudeArrivalSender,
    ) {
        let session_id = live.session_id;
        let boundary = if hook_event_name == "UserPromptSubmit" {
            DeliveryBoundary::Prompt
        } else {
            DeliveryBoundary::Tool
        };
        let port = self.dependencies.session_message_readings.port();
        let notes = match port.filter(|port| {
            live.spawn_bound_legs.agent.is_none()
                && !request_id.withdrawn.is_cancelled()
                && port.has_notes(session_id, boundary)
        }) {
            Some(port) => match port
                .take_notes(
                    session_id,
                    NoteSubmission {
                        boundary,
                        provider: crate::DESCRIPTOR.provider_id(),
                        conversation: live.provider_session_id.clone(),
                        input: request_id.wire.clone(),
                        available_bytes: READ_PAGE_MAX_BYTES,
                        receipts: None,
                    },
                )
                .await
            {
                Ok(notes) => notes,
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        %session_id,
                        "could not read delivery notes for the next step"
                    );
                    None
                }
            },
            None => None,
        };
        let mut answer = ClaudeHookAnswer::Pass;
        let mut unsent = None;
        if let Some(notes) = notes {
            if let Some(echo) = notes.echo
                && request_id
                    .notes
                    .expect(arrivals, hook_event_name, &notes.text, echo)
            {
                answer = ClaudeHookAnswer::AddContext {
                    hook_event_name,
                    context: notes.text,
                };
                unsent = Some(notes.settle);
            } else if let Err(error) = (notes.settle)(NoteReceipt::Refused).await {
                tracing::error!(error = &error as &(dyn Error + 'static), %session_id, "could not release unused delivery notes");
            }
        }
        let echo = request_id.notes.clone();
        let written = write_claude_answer(
            &*live.channel,
            &session_id,
            &live.admitted_provider_account_id(),
            request_id,
            Ok(raw_answer(&answer)),
        )
        .await;
        if matches!(written, Err(ClaudeWriteDelivery::Unsent))
            && let Some(settle) = unsent
        {
            echo.unsent();
            if let Err(error) = settle(NoteReceipt::Refused).await {
                tracing::error!(error = &error as &(dyn Error + 'static), %session_id, "could not release unsent delivery notes");
            }
        }
    }
}
