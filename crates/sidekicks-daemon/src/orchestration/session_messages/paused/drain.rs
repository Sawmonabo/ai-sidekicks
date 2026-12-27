//! The durable head owns ordering until the provider takes it or the service settles it.

use super::super::peers::Admission;
use super::{Progress, SessionMessageService, SessionSendError, initial_state};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_provider::driver::contract::error::{DriverError, is_session_turn_in_flight};
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageReceipt, SessionMessageSender,
    SessionMessageSent, SessionMessageTarget,
};
use sidekicks_session::messaging::paused_queue::{
    HeldMessage, MessageSource, attempt_statement, receiver_record,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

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
            let head = self.delivery_head(target).await?;
            let Some(held) = head.next else {
                if head.withheld {
                    self.wait_for_writer(target, false, None)?;
                }
                break;
            };
            if held.send.target_session_id != target
                || held.send.source_session_id != held.source.address()
            {
                return Err(SessionSendError::Internal(
                    "The queued message belongs to another exchange.".into(),
                ));
            }
            let context = self.restore_sender(held.source, &held.send).await?;
            let delivery = SessionMessageDelivery {
                target: if matches!(
                    held.send.content,
                    Some(SessionMessageKind::TaskResult { .. })
                ) {
                    SessionMessageTarget::Caller {
                        session_id: target,
                        conversation: held
                            .send
                            .receiver_conversation
                            .ok_or(SessionSendError::Denied)?,
                    }
                } else {
                    SessionMessageTarget::Hosted(target)
                },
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
            // A reserved message might have arrived before a crash or a lost answer.
            // A grant controls dispatch, never observation of a previous handoff.
            if held.attempts > 0 {
                let receipt = self.queued_receipt(&held, &context, &delivery).await;
                match receipt {
                    Ok(SessionMessageReceipt::Absent)
                        if held.attempts == 1 && !webhook && !remote => {}
                    Ok(SessionMessageReceipt::Absent) => {
                        send.state = SessionMessageState::NotDelivered;
                        send.reason = Some("The provider did not take this message.".into());
                        self.write_move(send, &context, None, Progress::Continued(&held))
                            .await?;
                        continue;
                    }
                    result => {
                        // Keep uncertainty on the same open index as a send awaiting an echo.
                        // The queue transfer commits the actual receipt before releasing its wait.
                        let turn = match result {
                            Ok(SessionMessageReceipt::Delivered { turn_record }) => {
                                send.state = SessionMessageState::Delivered;
                                turn_record.filter(|_| {
                                    matches!(delivery.kind, SessionMessageKind::Message { .. })
                                })
                            }
                            other => {
                                if let Err(error) = other
                                    && !webhook
                                {
                                    tracing::warn!(
                                        error = &error as &(dyn std::error::Error + 'static),
                                        "could not verify a queued message"
                                    );
                                }
                                send.state = SessionMessageState::Sent;
                                None
                            }
                        };
                        send.receiver_run_id = turn
                            .as_deref()
                            .and_then(|id| sidekicks_contracts::run::id::RunId::new(id).ok());
                        send.starts_turn = send.receiver_run_id.is_some();
                        send.receiver_turn_number = None;
                        self.write_move(
                            send.clone(),
                            &context,
                            send.receiver_run_id,
                            Progress::Continued(&held),
                        )
                        .await?;
                        if !self.states.resume(&delivery, context.clone()) {
                            return Err(SessionSendError::Denied);
                        }
                        if send.state == SessionMessageState::Delivered {
                            self.resume_receipt(send, context, turn);
                        } else {
                            self.states.accepted(&send.message_id);
                        }
                        continue;
                    }
                }
            }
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
            self.writer
                .write(vec![attempt_statement(&held, true)])
                .await
                .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            let changes = webhook.then(|| self.log.change_count(&target));
            if !self.states.resume(&delivery, context.clone()) {
                return Err(SessionSendError::Denied);
            }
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
                    self.states.queued(&send.message_id);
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
                Err(SessionSendError::Driver(DriverError::Unanswered(_))) => {
                    self.states.queued(&send.message_id);
                    continue;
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
            self.write_move(send, &context, None, Progress::Continued(&held))
                .await?;
        }
        Ok(())
    }

    async fn queued_receipt(
        &self,
        held: &HeldMessage,
        context: &super::SendContext,
        delivery: &SessionMessageDelivery,
    ) -> Result<SessionMessageReceipt, SessionSendError> {
        let target = context.target_session_id;
        if (self.directory.read_damaged_from_sequence)(&target).is_some() {
            return Ok(SessionMessageReceipt::Unconfirmed);
        }
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &target, None);
        let original = held.send.clone();
        let Some((_, opening)) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                receiver_record(reader, &original, bound).map_err(SessionSendError::from)
            })
            .await?
        else {
            return Ok(SessionMessageReceipt::Unconfirmed);
        };
        self.provider_receipt(
            context,
            matches!(delivery.kind, SessionMessageKind::Message { .. }),
            delivery.message_id,
            opening,
        )
        .await
    }
}
