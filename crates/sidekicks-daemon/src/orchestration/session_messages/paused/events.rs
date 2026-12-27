//! Keep one copy of a message in each endpoint's own tool events.

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageOrigin;
use sidekicks_contracts::session::messaging::{
    SessionMessageKind, SessionMessageState, SessionMessageUpdatedPayload,
};
use sidekicks_contracts::session::methods::UNTITLED_PROJECT_NAME;
use sidekicks_contracts::session::tool::SessionToolUpdate;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageArrival;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::messaging::paused_queue::has_message_key;
use sidekicks_session::queue_store::session_takes_messages_statement;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventLinkage,
};

use super::{MessageAppend, SessionMessageService, SessionSendError};

impl SessionMessageService {
    /// A terminal provider may report an arrival the daemon did not send.
    pub(in crate::orchestration::session_messages) async fn record_arrival(
        &self,
        arrival: SessionMessageArrival,
    ) -> Result<(), SessionSendError> {
        let target = arrival.session_id;
        let _hold = self.deliveries.acquire(target).await;
        // A late echo after the original send closed must not become a new arrival.
        let id = arrival.message_id.clone();
        if self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                has_message_key(reader, target, &id).map_err(SessionSendError::from)
            })
            .await?
        {
            return Ok(());
        }
        let payload = SessionMessageUpdatedPayload {
            receiver_conversation: None,
            message_id: arrival.message_id,
            source_session_id: arrival.from_session.unwrap_or_else(|| arrival.from.clone()),
            source_name: arrival
                .from_name
                .unwrap_or_else(|| UNTITLED_PROJECT_NAME.to_owned()),
            target_session_id: target,
            target_name: target.to_string(),
            sender_origin: SessionMessageOrigin::Terminal,
            is_terminal_target: false,
            starts_turn: arrival.is_turn_start,
            receiver_run_id: arrival.run_id,
            receiver_turn_number: arrival.peer_turn_number,
            turn_record: None,
            waiting: false,
            queued_for_resume: false,
            state: SessionMessageState::Delivered,
            reason: None,
            content: arrival.body.map(|body| SessionMessageKind::Answer { body }),
            attachments: arrival.attachments,
            run_id: arrival.run_id,
            tool_call_id: None,
            by_person: false,
        };
        let (envelope, mut options) = self.message_event(target, payload)?;
        options
            .transactional_prelude
            .push(session_takes_messages_statement(&target));
        self.log
            .append_together(vec![(envelope, options)])
            .await
            .map_err(SessionEventAppendError::from)?;
        Ok(())
    }

    /// Build just the hosted sides. The first local event is the durable copy. A receiver
    /// needs the words at queueing and delivery, never on each subsequent change.
    pub(in crate::orchestration::session_messages) fn delivery_events(
        &self,
        send: &SessionMessageUpdatedPayload,
        sender: bool,
        receiver: bool,
        initial: bool,
        receiver_run_id: Option<RunId>,
        already_recorded: bool,
    ) -> Result<Vec<MessageAppend>, SessionSendError> {
        let mut events = Vec::with_capacity(2);
        if sender {
            let source = SessionId::new(&send.source_session_id)
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
            let mut payload = send.clone();
            if !initial {
                payload.content = None;
                payload.attachments.clear();
            }
            events.push(self.message_event(source, payload)?);
        }
        if receiver {
            let mut payload = send.clone();
            payload.run_id = receiver_run_id;
            payload.tool_call_id = None;
            if already_recorded
                || ((sender || !initial)
                    && !matches!(
                        send.state,
                        SessionMessageState::Queued | SessionMessageState::Delivered
                    ))
            {
                payload.content = None;
                payload.attachments.clear();
            }
            events.push(self.message_event(send.target_session_id, payload)?);
        }
        Ok(events)
    }

    fn message_event(
        &self,
        session_id: SessionId,
        send: SessionMessageUpdatedPayload,
    ) -> Result<MessageAppend, SessionSendError> {
        let correlation_id = FreeFormText::new(send.message_id.clone())
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        let draft = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::SessionToolUpdated(SessionToolUpdate::Message(Box::new(send))),
        )?;
        Ok(self.appender.envelope_of(
            draft,
            SessionEventLinkage {
                correlation_id: Some(correlation_id),
                transactional_prelude: vec![session_exists_statement(&session_id)],
                ..Default::default()
            },
        )?)
    }
}
