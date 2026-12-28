//! Live and imported speech share one transcript format, independent of coding runs.

use sidekicks_contracts::event::declared_variants::{AgentOutputPayload, VoiceAgentOutputPayload};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::queue::UserMessageSentPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::voice::MessageOrigin;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::voice::call::SpokenMessage;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventDraftError};

use crate::auto_title::message_first_words;

/// Only the live call knows the device that supplied its microphone.
pub fn spoken_message(
    session_id: SessionId,
    device_id: Option<DeviceId>,
    spoken: SpokenMessage,
) -> Result<SessionEventDraft, SessionEventDraftError> {
    let SpokenMessage { text, answer_id } = spoken;
    if let Some(provider_message_id) = answer_id {
        let event =
            SessionEvent::AgentMessageSent(AgentOutputPayload::Voice(VoiceAgentOutputPayload {
                session_id,
                origin: MessageOrigin::Value,
                provider_message_id,
                run_id: None,
                provider_block: None,
                source_epoch: None,
                source_position: None,
                content_type: Some(FreeFormText::new("text/plain".to_owned()).expect("media type")),
                content_length: None,
                content_encoding: None,
            }));
        return Ok(SessionEventDraft::of_session(session_id, &event)?
            .with_content_body(text.into_string()));
    }
    let actor = device_id.as_ref().map_or("person", DeviceId::as_str);
    SessionEventDraft::new(
        UserMessageSentPayload {
            attachments: Vec::new(),
            mentions: Vec::new(),
            file_mentions: Vec::new(),
            session_id,
            actor: FreeFormText::new(actor.to_owned()).expect("a device id fits the actor field"),
            device_id,
            origin: Some(MessageOrigin::Value),
            first_words: message_first_words(text.as_str(), &[]),
            message: text,
            provider_prompt_digest: None,
            queue_item_id: None,
            client_idempotency_key: None,
            run_id: None,
            answers_question_id: None,
            picked_labels: None,
            answer_pages: None,
            plan_message: None,
            cloud_task: None,
        },
        SessionEvent::UserMessageSent,
    )
}
