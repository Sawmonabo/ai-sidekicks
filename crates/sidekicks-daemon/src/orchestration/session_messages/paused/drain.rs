//! The durable head owns ordering until the provider takes it or the service settles it.

use super::super::peers::Admission;
use super::{Progress, SessionMessageService, SessionSendError, initial_state};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_provider::driver::contract::error::{DriverError, is_session_turn_in_flight};
use sidekicks_provider::driver::run_control::FindTakenMessagesParams;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender, SessionMessageSent,
    SessionMessageTarget,
};
use sidekicks_session::messaging::paused_queue::{MessageSource, attempt_statement, next_held};
use sidekicks_store::database::connection::read_pool::ReadLength;

impl SessionMessageService {
    pub(super) async fn drain(&self, target: SessionId) -> Result<(), SessionSendError> {
        if self.accepting(target).await? && !self.paused(target).await? {
            self.drain_running(target).await?;
        }
        Ok(())
    }

    pub(in crate::orchestration::session_messages) async fn drain_running(
        &self,
        target: SessionId,
    ) -> Result<(), SessionSendError> {
        while !self.stop.is_cancelled() {
            let next = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    next_held(reader, target).map_err(SessionSendError::from)
                })
                .await?;
            let Some(held) = next else { break };
            if held.send.target_session_id != target
                || held.send.source_session_id != held.source.address()
            {
                return Err(SessionSendError::Internal(
                    "The queued message belongs to another exchange.".into(),
                ));
            }
            let context = self.restore_sender(held.source, &held.send).await?;
            let delivery = SessionMessageDelivery {
                target: SessionMessageTarget::Hosted(target),
                message_id: QueueItemId::new(&held.send.message_id)
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?,
                sender: match held.source {
                    MessageSource::Webhook(id) => SessionMessageSender::Webhook(id),
                    _ => context.peer_sender().ok_or(SessionSendError::Denied)?,
                },
                sender_name: held.send.source_name.clone(),
                attachments: held.send.attachments.clone(),
                kind: held.send.content.clone().ok_or_else(|| {
                    SessionSendError::Internal("a queued send has no contents".into())
                })?,
            };
            let mut send = held.send.clone();
            let webhook = matches!(held.source, MessageSource::Webhook(_));
            let remote = matches!(held.source, MessageSource::Remote(_));
            if remote
                && held.attempts == 0
                && matches!(delivery.kind, SessionMessageKind::Message { .. })
            {
                match self
                    .remote_admission(&context, delivery.message_id, Admission::Queued)
                    .await?
                {
                    None => break,
                    Some(true) => {}
                    Some(false) => {
                        send.state = SessionMessageState::NotDelivered;
                        send.reason = Some("Access to the sending computer ended.".into());
                        self.write_move(send, &context, None, Progress::Continued(&held))
                            .await?;
                        continue;
                    }
                }
            }
            if !self
                .sender_allowed(&context, &send, delivery.message_id)
                .await?
            {
                send.state = SessionMessageState::NotDelivered;
                send.reason = Some("The original webhook grant no longer applies.".into());
                self.write_move(send, &context, None, Progress::Continued(&held))
                    .await?;
                continue;
            }
            if !self.can_drain(target, held.source).await? {
                break;
            }
            if held.attempts > 0 {
                // A restart can lose a provider answer even before the handoff
                // event commits. Never treat a failed lookup as an absent id.
                let listing = self.directory.read_entries().await?;
                let Some(entry) = Self::recipient(&listing, &context, &delivery.kind) else {
                    if !self.can_drain(target, held.source).await? {
                        break;
                    }
                    send.state = SessionMessageState::NotDelivered;
                    send.reason =
                        Some("The original receiving conversation could not be verified.".into());
                    self.write_move(send, &context, None, Progress::Continued(&held))
                        .await?;
                    continue;
                };
                let driver = self.directory.providers.lookup(&entry.provider)?;
                let lookup = driver
                    .find_taken_messages(FindTakenMessagesParams {
                        session_id: target,
                        run_id: send.receiver_run_id,
                        message_ids: vec![delivery.message_id],
                    })
                    .await;
                match lookup {
                    Ok(result) if result.taken == [delivery.message_id] => {
                        send.state = SessionMessageState::Delivered;
                    }
                    Ok(result)
                        if result.unreadable.is_empty()
                            && result.taken.is_empty()
                            && held.attempts == 1
                            && !webhook
                            && !remote => {}
                    Ok(_) => {
                        send.state = SessionMessageState::NotDelivered;
                        send.reason = Some("The provider could not confirm delivery.".to_owned());
                    }
                    Err(error) => {
                        if !webhook {
                            tracing::warn!(error = &error as &(dyn std::error::Error + 'static), session_id = %target, "could not verify a queued message");
                        }
                        send.state = SessionMessageState::NotDelivered;
                        send.reason = Some("The provider could not confirm delivery.".to_owned());
                    }
                }
                if matches!(
                    send.state,
                    SessionMessageState::Delivered | SessionMessageState::NotDelivered
                ) {
                    self.write_move(send, &context, None, Progress::Continued(&held))
                        .await?;
                    continue;
                }
                if !self.can_drain(target, held.source).await? {
                    break;
                }
            }
            self.writer
                .write(vec![attempt_statement(&held, true)])
                .await
                .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            let changes = webhook.then(|| self.log.change_count(&target));
            self.states.open(&delivery, context.clone(), None);
            let result = self.hand_over(delivery, &context, None, false).await;
            let result = match result {
                Err(SessionSendError::Driver(error))
                    if webhook && is_session_turn_in_flight(&error) =>
                {
                    Ok(SessionMessageSent::Queued)
                }
                outcome => outcome,
            };
            match result {
                Ok(SessionMessageSent::Queued) => {
                    self.states.close(&send.message_id);
                    self.writer
                        .write(vec![attempt_statement(&held, false)])
                        .await
                        .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
                    if let Some(changes) = changes {
                        self.wait_for_writer(target, true, Some(changes))?;
                    }
                    break;
                }
                Ok(result) => (send.state, send.reason) = initial_state(&result),
                Err(SessionSendError::Driver(DriverError::Unanswered(_))) if webhook || remote => {
                    // The provider may have taken it. Keep the reservation for a
                    // receipt lookup, never a second dispatch.
                    self.states.close(&send.message_id);
                    continue;
                }
                Err(error @ SessionSendError::Driver(DriverError::Unanswered(_))) => {
                    // A transport failure can come after the provider took the message.
                    // Keep its original id for the history check on the next drain.
                    self.states.close(&send.message_id);
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        session_id = %target,
                        "could not confirm a message, leaving it queued"
                    );
                    break;
                }
                Err(error) => {
                    send.state = SessionMessageState::NotDelivered;
                    send.reason = Some(if webhook {
                        "Delivery failed.".into()
                    } else {
                        error.to_string()
                    });
                }
            }
            if send.state != SessionMessageState::Sent {
                self.states.close(&send.message_id);
            }
            self.write_move(send, &context, None, Progress::Continued(&held))
                .await?;
        }
        Ok(())
    }
}
