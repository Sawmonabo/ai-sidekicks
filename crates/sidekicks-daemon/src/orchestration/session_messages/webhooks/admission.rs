//! Authentication precedes reading the request body. Admission rereads the immutable
//! subscription under the delivery lock and commits the key with the first queued event.

use std::sync::Arc;

use futures::{FutureExt as _, future::BoxFuture};
use serde_json::Value;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{
    SessionMessageKind, SessionMessageState, SessionWebhookEvent, SessionWebhookId,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::session_messages::{
    EventGrant, SessionMessageDelivery, SessionMessageSender, SessionMessageTarget,
};
use sidekicks_provider::port::session_message_reading_publisher::EventHandoff;
use sidekicks_session::messaging::paused_queue::{MessageSource, event_queue_full};
use sidekicks_session::messaging::webhooks::Subscription;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::triggers::{
    SessionHookDelivery, SessionHookOutcome, SessionHooks, WebhookDeliveryId, WebhookDigest,
};
use url::Url;

use super::super::paused::{Progress, payload_of};
use super::super::states::SendContext;
use super::{Destination, SessionMessageService, SessionSendError};

impl SessionHooks for SessionMessageService {
    fn authenticate<'a>(
        self: Arc<Self>,
        subscription: &'a str,
        presented: &'a WebhookDigest,
    ) -> BoxFuture<'a, Result<Option<SessionHookDelivery>, PortError>> {
        async move {
            let Ok(id) = SessionWebhookId::new(subscription) else {
                return Ok(None);
            };
            let found = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    Subscription::read(reader, id).map_err(SessionSendError::from)
                })
                .await?;
            let valid = presented.matches(found.as_ref().map_or("", |grant| &grant.digest));
            let Some(grant) = found.filter(|_| valid && !self.stop.is_cancelled()) else {
                return Ok(None);
            };
            let deliver: SessionHookDelivery = Box::new(move |key, value| {
                async move { self.enqueue_webhook(grant, key, value).await }.boxed()
            });
            Ok(Some(deliver))
        }
        .boxed()
    }
}

impl SessionMessageService {
    async fn enqueue_webhook(
        &self,
        original: Subscription,
        key: WebhookDeliveryId,
        value: Value,
    ) -> Result<SessionHookOutcome, PortError> {
        use SessionHookOutcome as Outcome;
        let Ok(event) = serde_json::from_value::<SessionWebhookEvent>(value) else {
            return Ok(Outcome::Invalid);
        };
        if !valid_data(&event) {
            return Ok(Outcome::Invalid);
        }
        let session = original.session;
        let Some(_hold) = self
            .stop
            .run_until_cancelled(self.deliveries.acquire(session))
            .await
        else {
            return Ok(Outcome::Refused);
        };
        let key_hash = hash(key.as_str().as_bytes());
        let body_hash = hash(&serde_json::to_vec(&event)?);
        let directory = Arc::clone(&self.directory);
        let admitted = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(grant) = Subscription::read(&snapshot, original.id)? else {
                    return Ok::<_, SessionSendError>(Err(Outcome::Refused));
                };
                if grant.session != session
                    || grant.digest != original.digest
                    || grant.target != original.target
                    || grant.source != original.source
                    || grant.events != original.events
                {
                    return Ok(Err(Outcome::Refused));
                }
                if let Some(prior) = grant.prior_payload(&snapshot, &key_hash)? {
                    return Ok(Err(if prior == body_hash {
                        Outcome::Duplicate
                    } else {
                        Outcome::Conflict
                    }));
                }
                if !grant.events.as_slice().contains(&event.event)
                    || event_queue_full(&snapshot, session, EventGrant::Webhook(grant.id))?
                {
                    return Ok(Err(Outcome::Refused));
                }
                let Some(mut destination) = Destination::read(&snapshot, &directory, session)?
                    .filter(|d| d.target == grant.target)
                else {
                    return Ok(Err(Outcome::Refused));
                };
                let message = QueueItemId::try_from(mint_uuid_v7()).expect("a minted message id");
                destination
                    .guards
                    .push(grant.receipt(&key_hash, &body_hash, message));
                Ok(Ok((grant, event, message, destination)))
            })
            .await?;
        let (grant, event, message_id, destination) = match admitted {
            Ok(admission) => admission,
            Err(answer) => return Ok(answer),
        };
        if self.stop.is_cancelled() {
            return Ok(Outcome::Refused);
        }
        self.enqueue_event(
            session,
            (Some(destination.target.conversation), destination.guards),
            message_id,
            EventGrant::Webhook(grant.id),
            grant.source.into_string(),
            SessionMessageKind::Webhook(event),
        )
        .await?;
        Ok(Outcome::Queued)
    }

    // The caller holds the delivery gate. Both grants commit their evidence with the queue row.
    pub(super) async fn enqueue_event(
        &self,
        session: SessionId,
        (conversation, guards): (Option<SessionId>, Vec<WriteStatement>),
        message_id: QueueItemId,
        grant: EventGrant,
        sender_name: String,
        kind: SessionMessageKind,
    ) -> Result<(), SessionSendError> {
        let delivery = SessionMessageDelivery {
            target: SessionMessageTarget::Hosted(session),
            message_id,
            sender: SessionMessageSender::Event(grant),
            sender_name,
            attachments: Vec::new(),
            kind,
        };
        let context = SendContext {
            source: MessageSource::Event(grant),
            target_session_id: session,
            sender_name: delivery.sender_name.clone(),
            target_name: session.to_string(),
            selected_conversation: conversation,
            is_terminal_target: false,
            terminal_receiver: None,
            run_id: None,
            tool_call_id: None,
            waiting: false,
            composer_mentions: None,
            composer_attachments: Vec::new(),
        };
        let send = payload_of(delivery, &context, SessionMessageState::Queued, None);
        self.write_move(send, &context, None, Progress::Initial(&guards))
            .await?;
        self.schedule_delivery(session);
        Ok(())
    }

    /// Only the exact opted-in event may move through the external sender route.
    pub(in crate::orchestration::session_messages) async fn sender_allowed(
        &self,
        context: &SendContext,
        send: &sidekicks_contracts::session::messaging::SessionMessageUpdatedPayload,
        message: QueueItemId,
    ) -> Result<bool, SessionSendError> {
        let MessageSource::Event(grant) = context.source else {
            return Ok(!matches!(
                &send.content,
                Some(SessionMessageKind::Webhook(_) | SessionMessageKind::RequestUpdate { .. })
            ));
        };
        if send.is_terminal_target
            || send.by_person
            || send.waiting
            || !send.attachments.is_empty()
            || send.run_id.is_some()
            || send.tool_call_id.is_some()
            || context.target_session_id != send.target_session_id
            || context.source.address() != send.source_session_id
            || context.source.origin() != send.sender_origin
        {
            return Ok(false);
        }
        match (grant, &send.content) {
            (EventGrant::Webhook(id), Some(SessionMessageKind::Webhook(event))) => {
                self.webhook_allowed(
                    id,
                    send.target_session_id,
                    message,
                    &send.source_name,
                    event,
                    send.receiver_conversation,
                )
                .await
            }
            (EventGrant::RequestWatch(id), Some(SessionMessageKind::RequestUpdate { .. })) => self
                .request_allowed(context, id, message, None)
                .await
                .map(|guard| guard.is_some()),
            _ => Ok(false),
        }
    }

    // The receipt and the complete original sender, event and address must still match.
    async fn webhook_allowed(
        &self,
        id: SessionWebhookId,
        target: SessionId,
        message: QueueItemId,
        source: &str,
        event: &SessionWebhookEvent,
        reference: Option<SessionId>,
    ) -> Result<bool, SessionSendError> {
        let directory = Arc::clone(&self.directory);
        let body_hash = hash(
            &serde_json::to_vec(event)
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?,
        );
        let source = source.to_owned();
        let name = event.event.clone();
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(grant) = Subscription::read(&snapshot, id)? else {
                    return Ok(false);
                };
                Ok(grant.session == target
                    && grant.source.as_str() == source
                    && grant.events.as_slice().contains(&name)
                    && Some(grant.target.conversation) == reference
                    && grant.accepted(&snapshot, message, &body_hash)?
                    && Destination::read(&snapshot, &directory, target)?
                        .is_some_and(|d| d.target == grant.target))
            })
            .await
    }

    // The provider opened or resumed its actual process while admission was in progress.
    pub(in crate::orchestration::session_messages) async fn verify_destination(
        &self,
        handoff: EventHandoff,
    ) -> Result<Option<Vec<WriteStatement>>, SessionSendError> {
        let session = handoff.session_id;
        let Some(context) = self.states.context(&handoff.message_id.to_string()) else {
            return Ok(None);
        };
        if context.source != MessageSource::Event(handoff.grant)
            || context.target_session_id != session
            || self.stop.is_cancelled()
        {
            return Ok(None);
        }
        let id = match handoff.grant {
            EventGrant::RequestWatch(id) => {
                return self
                    .request_allowed(&context, id, handoff.message_id, Some(handoff))
                    .await;
            }
            EventGrant::Webhook(id) => id,
        };
        let directory = Arc::clone(&self.directory);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(grant) = Subscription::read(&snapshot, id)? else {
                    return Ok(None);
                };
                Ok((grant.session == session
                    && grant.target.payer == handoff.account_id
                    && context.selected_conversation == Some(grant.target.conversation)
                    && Destination::read(&snapshot, &directory, session)?.is_some_and(|dest| {
                        dest.target == grant.target && dest.native == handoff.native
                    }))
                .then(Vec::new))
            })
            .await
    }
}

fn hash(value: &[u8]) -> String {
    blake3::hash(value).to_hex().to_string()
}

fn valid_data(event: &SessionWebhookEvent) -> bool {
    if !super::valid_event(event.event.as_str())
        || event
            .body
            .as_str()
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return false;
    }
    let Some(link) = &event.link else {
        return true;
    };
    let Ok(address) = Url::parse(link.as_str()) else {
        return false;
    };
    if link.as_str().chars().any(char::is_control)
        || !address.username().is_empty()
        || address.password().is_some()
    {
        return false;
    }
    // Ordinary check links can carry a job, attempt, anchor or other navigation state.
    // A signed link or embedded authorization must stay out of the durable transcript.
    let private = |key: &str| {
        let key = key.to_ascii_lowercase().replace(['-', '_'], "");
        [
            "token",
            "secret",
            "password",
            "signature",
            "authorization",
            "credential",
            "apikey",
            "bearer",
            "sessionid",
        ]
        .iter()
        .any(|part| key.contains(part))
            || matches!(key.as_str(), "sig" | "key" | "auth" | "code")
    };
    !address.query_pairs().any(|(key, _)| private(&key))
        && !address.fragment().is_some_and(|value| {
            url::form_urlencoded::parse(value.as_bytes()).any(|(key, _)| private(&key))
        })
}
