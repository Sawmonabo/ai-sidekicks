//! Supply delivery outcomes as context in a lead hook, without submitting a user message.

use std::error::Error;

use sidekicks_provider::port::session_message_reading_publisher::DeliveryBoundary;

use super::ClaudeDeliveryStream;
use crate::hooks::callbacks::answer_claude_request;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::inbound::ClaudeInboundRequestId;

impl ClaudeDeliveryStream {
    /// Answer even if the store failed. Only a written answer consumes its notes.
    pub(crate) async fn answer_delivery_notes(
        &self,
        live: &LiveClaudeSession,
        request_id: ClaudeInboundRequestId,
        hook_event_name: &'static str,
    ) {
        let session_id = live.session_id;
        let boundary = if hook_event_name == "UserPromptSubmit" {
            DeliveryBoundary::Prompt
        } else {
            DeliveryBoundary::Tool
        };
        let port = self.dependencies.session_message_readings.port();
        let notes = match port.filter(|port| {
            live.spawn_bound_legs.agent.is_none() && port.has_notes(session_id, boundary)
        }) {
            Some(port) => match port.take_notes(session_id, boundary).await {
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
        let (answer, receipt) = match notes {
            Some(notes) => (
                ClaudeHookAnswer::AddContext {
                    hook_event_name,
                    context: notes.text,
                },
                Some(notes.acknowledge),
            ),
            None => (ClaudeHookAnswer::Pass, None),
        };
        if answer_claude_request(
            &*live.channel,
            &session_id,
            &live.admitted_provider_account_id(),
            request_id,
            &answer,
        )
        .await
            && let Some(receipt) = receipt
            && let Err(error) = receipt.await
        {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                %session_id,
                "could not record the delivery notes Claude Code took"
            );
        }
    }
}
