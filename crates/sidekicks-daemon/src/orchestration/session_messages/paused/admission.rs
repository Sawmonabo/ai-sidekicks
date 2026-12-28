//! Reserve the exact provider handoff before it can become visible to either side.

use std::error::Error;

use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::messaging::{SessionMessageState, SessionMessageUpdatedPayload};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSent, SessionWaitEnd,
};
use sidekicks_session::messaging::paused_queue::{MessageSource, read_open_send};
use sidekicks_session::messaging::{SessionMessagingError, receipts};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;

use super::super::send::Arrival;
use super::super::states::SendMove;
use super::{
    Progress, SendContext, SessionMessageService, SessionSendError, ToolSender, admit_sender,
    initial_state, payload_of,
};

impl SessionMessageService {
    pub(in crate::orchestration::session_messages) async fn deliver(
        &self,
        delivery: SessionMessageDelivery,
        context: &SendContext,
        sender: Option<&ToolSender>,
        claim: Option<&WriteStatement>,
    ) -> Result<(WireInstant, SessionMessageSent, bool), SessionSendError> {
        let id = delivery.message_id;
        let target = context.target_session_id;
        let progress = Progress::Submission {
            tool: sender,
            claim,
        };
        let app_record = !context.is_terminal_target || context.composer_mentions.is_some();
        if app_record && !self.accepting(target).await? {
            let refusal = SessionMessageSent::Refused {
                words: "The receiving session is closed or deleted.".to_owned(),
            };
            let (state, reason) = initial_state(&refusal);
            let send = payload_of(delivery, context, state, reason);
            return Ok((
                self.write_move(send, context, None, progress).await?,
                refusal,
                false,
            ));
        }
        let paused = !context.is_terminal_target && self.paused(target).await?;
        if context.composer_mentions.is_some() {
            self.require_writer(context.source.peer_id().ok_or(SessionSendError::Denied)?)
                .await?;
        }
        admit_sender(sender).await?;
        let mut send = payload_of(delivery.clone(), context, SessionMessageState::Queued, None);
        send.queued_for_resume = paused;
        let time = self.write_move(send, context, None, progress).await?;
        // The queued message and wait now belong to the daemon. A later storage
        // failure must not cancel the wait or invite another provider attempt.
        let result = if context.is_terminal_target {
            self.send_terminal(delivery, context).await
        } else {
            self.states.queued(&id.to_string());
            if paused {
                return Ok((time, SessionMessageSent::Queued, true));
            }
            // Immediate and paused sends share the same ordering and reservation.
            async {
                self.drain_running(target).await?;
                self.receipt(id, &delivery.sender, &delivery.target, context.source)
                    .await?
                    .and_then(|prior| prior.recorded)
                    .map(|(_, result)| result)
                    .ok_or(SessionSendError::Denied)
            }
            .await
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::error!(
                    %id,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "the committed message needs a delivery receipt"
                );
                SessionMessageSent::Queued
            }
        };
        if context.waiting && matches!(outcome, SessionMessageSent::Refused { .. }) {
            // This call receives the refusal directly. Retire its observation before
            // releasing the delivery gate so a queued failure cannot also wake it.
            self.drop_wait(&id.to_string(), context).await?;
        }
        Ok((time, outcome, false))
    }

    async fn send_terminal(
        &self,
        delivery: SessionMessageDelivery,
        context: &SendContext,
    ) -> Result<SessionMessageSent, SessionSendError> {
        let id = delivery.message_id.to_string();
        let (event, mut send) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                read_open_send(reader, &id)?.ok_or(SessionSendError::Denied)
            })
            .await?;
        let prompt = matches!(delivery.kind, SessionMessageKind::Message { .. });
        let result = match self.hand_over(delivery, context, None, prompt).await {
            Ok(result) => result,
            Err(error) => SessionMessageSent::Refused {
                words: error.to_string(),
            },
        };
        (send.state, send.reason) = initial_state(&result);
        self.write_move(send, context, None, Progress::Reading(&event))
            .await?;
        Ok(result)
    }

    // Neither endpoint has a log. The open index carries only the route required
    // to observe the provider. Its disposition and the wait advance atomically.
    pub(super) async fn write_terminal(
        &self,
        send: SessionMessageUpdatedPayload,
        context: &SendContext,
        progress: Progress<'_>,
        initial: bool,
    ) -> Result<WireInstant, SessionSendError> {
        let time = WireInstant::now();
        let mut writes = Vec::new();
        if let Progress::Submission { tool, claim } = progress {
            super::super::send::require_sender(tool)?;
            writes.extend(claim.cloned());
            writes.extend(tool.and_then(|sender| sender.wait.clone()));
        }
        if send.state == SessionMessageState::Delivered {
            writes.extend(super::super::waits::wait_receipt(
                context,
                &send.message_id,
                send.turn_record.as_deref(),
            ));
        }
        writes.extend(
            receipts::terminal_progress(send, &time, initial, context.terminal_receiver.as_ref())
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?,
        );
        self.writer
            .write(writes)
            .await
            .map_err(SessionMessagingError::from)?;
        Ok(time)
    }
}

impl SendMove {
    // Several messages from the same sender can open one turn. Their callbacks
    // can arrive in a different order on restart, so use the turn, not the first
    // message to finish, as the provider's idempotency key.
    pub(super) fn reply(&self) -> Option<Arrival> {
        let context = &self.context;
        let target = context.source.peer_id()?;
        if context.waiting
            || target == context.target_session_id
            || matches!(context.source, MessageSource::Remote(_))
        {
            return None;
        }
        let body = match self.end.as_ref()? {
            SessionWaitEnd::Finished { answer } if !answer.is_empty() => answer.clone(),
            SessionWaitEnd::Failed { notice } => notice.clone(),
            SessionWaitEnd::Finished { .. }
            | SessionWaitEnd::Deleted {}
            | SessionWaitEnd::NotFound {}
            | SessionWaitEnd::NeedsPerson { .. } => return None,
        };
        let terminal = matches!(context.source, MessageSource::Terminal(_));
        let sender = MessageSource::peer(context.target_session_id, context.is_terminal_target);
        let mut hash = blake3::Hasher::new();
        hash.update(b"sidekicks.session.reply\0");
        hash.update(&[u8::from(terminal), u8::from(context.is_terminal_target)]);
        hash.update(uuid::Uuid::from(target).as_bytes());
        hash.update(uuid::Uuid::from(context.target_session_id).as_bytes());
        hash.update(&self.peer_turn_number.map_or(0, i64::from).to_le_bytes());
        hash.update(self.turn_record.as_deref()?.as_bytes());
        let mut bytes = [0; 16];
        hash.finalize_xof().fill(&mut bytes);
        let id = QueueItemId::try_from(uuid::Builder::from_custom_bytes(bytes).into_uuid())
            .expect("a scoped turn identifies one reply");
        Some(Arrival {
            target,
            terminal,
            sender,
            sender_name: context.target_name.clone(),
            kind: SessionMessageKind::Answer { body },
            id,
        })
    }
}
