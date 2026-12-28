//! The durable head owns ordering until the provider takes it or the service settles it.

use std::error::Error;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageState, SessionMessageUpdatedPayload};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::error::{
    DriverError, is_session_process_unavailable, is_session_turn_in_flight,
};
use sidekicks_provider::driver::run_control::DaemonTurnBindingError;
use sidekicks_provider::driver::session_messages::{
    EventGrant, RequestNotSent, SessionMessageDelivery, SessionMessageKind, SessionMessageReceipt,
    SessionMessageSender, SessionMessageSent, SessionMessageTarget,
};
use sidekicks_session::messaging::paused_queue::{
    HeldMessage, MessageSource, attempt_statement, receiver_record,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::ownership::admit;
use sidekicks_store::events::session::read::session_read_bound;

use super::super::peers::Admission;
use super::{Progress, SessionMessageService, SessionSendError, initial_state};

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
        let mut pending = Vec::new();
        let result = self.drain_held(target, &mut pending).await;
        // Earlier transfers still need observation if a later queue write failed.
        self.follow_receipts(pending);
        result
    }

    async fn drain_held(
        &self,
        target: SessionId,
        pending: &mut Vec<SessionMessageUpdatedPayload>,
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
                    MessageSource::Event(id) => SessionMessageSender::Event(id),
                    MessageSource::Hosted(_)
                    | MessageSource::Terminal(_)
                    | MessageSource::Remote(_) => {
                        context.peer_sender().ok_or(SessionSendError::Denied)?
                    }
                },
                sender_name: held.send.source_name.clone(),
                attachments: held.send.attachments.clone(),
                kind: held.send.content.clone().ok_or_else(|| {
                    SessionSendError::Internal("a queued send has no contents".into())
                })?,
            };
            let mut send = held.send.clone();
            let external = matches!(held.source, MessageSource::Event(_));
            let remote = matches!(held.source, MessageSource::Remote(_));
            // A reserved message might have arrived before a crash or a lost answer.
            // A grant controls dispatch, never observation of a previous handoff.
            if held.attempts > 0 {
                let reminder = held.source == MessageSource::Hosted(target)
                    && matches!(delivery.kind, SessionMessageKind::Reminder { .. });
                let receipt = self.queued_receipt(&held, &context, &delivery).await;
                match receipt {
                    Ok(SessionMessageReceipt::Absent)
                        if held.attempts == 1 && !external && !remote => {}
                    // After repeated interrupted reservations, a reminder goes to
                    // the open-send observer for fresh proof before another handoff.
                    Ok(SessionMessageReceipt::Absent) if !reminder => {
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
                                    && !external
                                {
                                    tracing::warn!(
                                        error = &RedactedError::new(&error)
                                            as &(dyn std::error::Error + 'static),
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
                            // A crash can precede the open-send write. Once transferred,
                            // follow the same receipt even if the original turn is still busy.
                            if reminder {
                                send.content = None;
                                pending.push(send);
                            }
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
            let request = matches!(
                held.source,
                MessageSource::Event(EventGrant::RequestWatch(_))
            );
            let _owner = if request {
                let Some(owner) = admit::<SessionSendError>(&self.directory.pool, target).await?
                else {
                    break;
                };
                if !self.can_drain(target, held.source).await? {
                    break;
                }
                Some(owner)
            } else {
                None
            };
            let allowed = match self
                .sender_allowed(&context, &send, delivery.message_id)
                .await
            {
                Err(SessionSendError::RequestRefresh(_)) => {
                    self.defer_request(target);
                    break;
                }
                result => result?,
            };
            if !allowed {
                send.state = SessionMessageState::NotDelivered;
                send.reason = Some("The original external grant no longer applies.".into());
                self.write_move(send, &context, None, Progress::Continued(&held))
                    .await?;
                continue;
            }
            // Watched updates reserve only after the driver's final destination check.
            if !request {
                if !self.can_drain(target, held.source).await? {
                    break;
                }
                self.writer
                    .write(vec![attempt_statement(&held, true, None)])
                    .await
                    .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            }
            let mut changes = external.then(|| self.log.change_count(&target));
            if !self.states.resume(&delivery, context.clone()) {
                return Err(SessionSendError::Denied);
            }
            let id = delivery.message_id;
            let result = self.hand_over(delivery, &context, None, false).await;
            let attempt = if request && matches!(result, Err(_) | Ok(SessionMessageSent::Queued)) {
                self.request_attempt(&context, id).await?
            } else {
                None
            };
            // Either side of final authorization can prove this input did not
            // start. A reservation without such evidence belongs to recovery.
            let retry = result
                .as_ref()
                .err()
                .filter(|_| request)
                .and_then(|error| RequestNotSent::find(error))
                .filter(|proof| proof.message_id == id)
                .map(|proof| proof.retry);
            let result = match result {
                Err(error) if retry == Some(false) => Err(error),
                Err(_) if retry == Some(true) => {
                    changes = None;
                    Ok(SessionMessageSent::Queued)
                }
                Err(_) if attempt.is_some() => {
                    self.states.accepted(&send.message_id);
                    Ok(SessionMessageSent::Sent)
                }
                // A failed pre-dispatch host read sent no input. Wait for the shared reader,
                // never for the run's own failure event, which would immediately retry.
                Err(error) if request && (self.stop.is_cancelled() || before_input(&error)) => {
                    changes = None;
                    Ok(SessionMessageSent::Queued)
                }
                Err(SessionSendError::Driver(error))
                    if external && is_session_turn_in_flight(&error) =>
                {
                    Ok(SessionMessageSent::Queued)
                }
                outcome => outcome,
            };
            match result {
                Ok(SessionMessageSent::Queued) => {
                    self.states.queued(&send.message_id);
                    if attempt.is_some() {
                        // Opening the failed run already woke its observers.
                        changes = None;
                    }
                    if !request || attempt.is_some() {
                        self.writer
                            .write(vec![attempt_statement(&held, false, attempt.as_ref())])
                            .await
                            .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
                    }
                    if let Some(changes) = changes {
                        self.wait_for_writer(target, true, Some(changes))?;
                    } else if request {
                        self.defer_request(target);
                    }
                    break;
                }
                Ok(result) => (send.state, send.reason) = initial_state(&result),
                Err(error) => {
                    send.state = SessionMessageState::NotDelivered;
                    send.reason = Some(if external {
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

// Called only without a final reservation. A lost reply to setup or a missing binding
// can then delay admission. A lost reply to input stays with the receipt observer.
fn before_input(error: &SessionSendError) -> bool {
    if matches!(error, SessionSendError::RequestRefresh(_)) {
        return true;
    }
    let SessionSendError::Driver(error) = error else {
        return false;
    };
    if matches!(error, DriverError::Unanswered(_)) || is_session_process_unavailable(error) {
        return true;
    }
    let error: &(dyn Error + 'static) = error;
    std::iter::successors(Some(error), |&cause| cause.source()).any(|cause| {
        if matches!(
            cause.downcast_ref::<SessionSendError>(),
            Some(SessionSendError::RequestRefresh(_))
        ) || matches!(
            cause.downcast_ref::<DaemonTurnBindingError>(),
            Some(DaemonTurnBindingError::NoProviderSession { .. })
        ) {
            return true;
        }
        let refusal = match cause.downcast_ref::<DriverError>() {
            Some(DriverError::Refused(refusal)) => Some(refusal.as_ref()),
            _ => cause.downcast_ref::<DomainError>(),
        };
        refusal.is_some_and(|refusal| {
            matches!(
                refusal.code,
                RefusalCode::ProviderAccountNotAuthenticated
                    | RefusalCode::ProviderAccountNotRegistered
                    | RefusalCode::SessionChangeRefused
            )
        })
    })
}
