//! A follow-up belongs to one opt-in, original hosting viewer and signed-in conversation.
//! The queue's first event holds the receipt. The link owns the delivery cursor.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::git::hosting::GitHostKind;
use sidekicks_contracts::git::links::RequestWatch;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageKind, SessionMessageState};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::session_messages::EventGrant;
use sidekicks_provider::port::session_message_reading_publisher::EventHandoff;
use sidekicks_session::messaging::paused_queue::{
    MessageSource, event_queue_full, pending_requests,
};
use sidekicks_session::messaging::webhooks::WebhookTarget;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::events::session::ownership::{admit, writable};
use sidekicks_workspace::git::links::{self, PortableLink};

use super::super::states::SendContext;
use super::{Destination, SessionMessageService, SessionSendError};
use crate::ipc::handlers::repo::actions::watch;

impl SessionMessageService {
    /// Atomically advance the watched request with its queue entry. A changed link, recipient
    /// or ownership decision refuses the whole write, leaving the worker's cursor unchanged.
    pub(crate) async fn request_update(
        self: &Arc<Self>,
        session: SessionId,
        previous: &PortableLink,
        updated: &PortableLink,
        text: String,
    ) -> Result<(), HandlerError> {
        let Some(id) = active_grant(previous) else {
            return Err(HandlerError::Canceled);
        };
        if active_grant(updated) != Some(id)
            || previous.viewer != updated.viewer
            || previous.link.request != updated.link.request
            || previous.position == updated.position
            || text.chars().any(char::is_control)
        {
            return Err(HandlerError::Canceled);
        }
        let grant = EventGrant::RequestWatch(id);
        let body = FreeFormText::new(text).map_err(|error| HandlerError::Internal(error.into()))?;
        let _delivery = self.deliveries.acquire(session).await;
        let _transition = self.transitions.acquire(session).await;
        let _owner = admit::<SessionSendError>(&self.directory.pool, session)
            .await
            .map_err(internal)?
            .ok_or(HandlerError::Canceled)?;
        let directory = Arc::clone(&self.directory);
        let mut destination = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if read_session_state(&snapshot, &session)? != Some(SessionState::Active)
                    || event_queue_full(&snapshot, session, grant)?
                {
                    return Err(SessionSendError::Denied);
                }
                Destination::read(&snapshot, &directory, session)?.ok_or(SessionSendError::Denied)
            })
            .await
            .map_err(internal)?;
        let message = QueueItemId::try_from(mint_uuid_v7()).expect("a minted message id");
        let binding = fingerprint(updated, &destination.target, message, &body);
        destination
            .guards
            .push(links::replace(session, previous, updated));
        if self.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        self.enqueue_event(
            session,
            destination,
            message,
            grant,
            source_name(updated).into(),
            SessionMessageKind::RequestUpdate {
                request: updated.link.request.clone(),
                body,
                binding,
            },
        )
        .await
        .map_err(internal)
    }

    // The caller holds delivery throughout verification and dispatch, including provider reopens.
    // Check the exact queue reservation again after the host read, without pinning a SQL reader.
    pub(super) async fn request_allowed(
        &self,
        context: &SendContext,
        grant: QueueItemId,
        message: QueueItemId,
        handoff: Option<EventHandoff>,
    ) -> Result<bool, SessionSendError> {
        let session = context.target_session_id;
        let Some(record) = self.current_watch(session, grant).await? else {
            return Ok(false);
        };
        let actions = self
            .request_actions
            .get()
            .and_then(Weak::upgrade)
            .ok_or(SessionSendError::RequestRefresh(HandlerError::Canceled))?;
        let Some(verified) = self
            .stop
            .run_until_cancelled(watch::verify(&actions, session, &record))
            .await
        else {
            return Err(SessionSendError::RequestRefresh(HandlerError::Canceled));
        };
        if !verified.map_err(SessionSendError::RequestRefresh)? {
            return Ok(false);
        }
        let directory = Arc::clone(&self.directory);
        let conversation = context.selected_conversation;
        let source = context.source;
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(held) = directory.delivery_head(&snapshot, session)?.next else {
                    return Ok(false);
                };
                let send = held.send;
                if held.source != source
                    || held.attempts != u8::from(handoff.is_some())
                    || send.message_id != message.to_string()
                {
                    return Ok(false);
                }
                let Some(SessionMessageKind::RequestUpdate {
                    request,
                    body,
                    binding,
                }) = send.content
                else {
                    return Ok(false);
                };
                let Some(destination) = Destination::read(&snapshot, &directory, session)? else {
                    return Ok(false);
                };
                Ok(writable(&snapshot, session)?
                    && read_session_state(&snapshot, &session)? == Some(SessionState::Active)
                    && send.target_session_id == session
                    && send.source_session_id == source.address()
                    && send.sender_origin == source.origin()
                    && send.source_name == source_name(&record)
                    && send.receiver_conversation == conversation
                    && send.state == SessionMessageState::Queued
                    && conversation == Some(destination.target.conversation)
                    && request == record.link.request
                    && binding == fingerprint(&record, &destination.target, message, &body)
                    && handoff.is_none_or(|opened| {
                        opened.account_id == destination.target.payer
                            && opened.native == destination.native
                    }))
            })
            .await
    }

    async fn current_watch(
        &self,
        session: SessionId,
        grant: QueueItemId,
    ) -> Result<Option<PortableLink>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if !writable(&snapshot, session)?
                    || read_session_state(&snapshot, &session)? != Some(SessionState::Active)
                {
                    return Ok(None);
                }
                let records = links::portable(&snapshot, session)
                    .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
                Ok(records
                    .into_iter()
                    .find(|record| active_grant(record) == Some(grant)))
            })
            .await
    }

    /// Reconcile held updates even when the session is paused or the last watch was removed.
    /// A transient host failure leaves the same queue head for the worker's next wake.
    pub(crate) async fn withdraw_stale_requests(self: &Arc<Self>) {
        let pending = self
            .directory
            .pool
            .read(ReadLength::Short, |reader| {
                pending_requests(reader).map_err(SessionSendError::from)
            })
            .await;
        let pending = match pending {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not read queued request updates"
                );
                return;
            }
        };
        for (session, source) in pending {
            if self.stop.is_cancelled() {
                return;
            }
            if let MessageSource::Event(EventGrant::RequestWatch(grant)) = source
                && let Err(error) = self.reconcile_request(session, grant).await
            {
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not reconcile a queued request update"
                );
            }
        }
    }

    async fn reconcile_request(
        &self,
        session: SessionId,
        grant: QueueItemId,
    ) -> Result<(), SessionSendError> {
        let _delivery = self.deliveries.acquire(session).await;
        let Some(_owner) = admit::<SessionSendError>(&self.directory.pool, session).await? else {
            return Ok(());
        };
        let source = EventGrant::RequestWatch(grant);
        if self.current_watch(session, grant).await?.is_none() {
            self.withdraw_events(session, source).await?;
            self.schedule_delivery(session);
        } else {
            let waiting = lock(&self.waiting_for_writer).contains(&session);
            if !waiting
                && !self.paused(session).await?
                && self.delivery_head(session).await?.next.is_some_and(|held| {
                    held.source == MessageSource::Event(source) && held.attempts == 0
                })
            {
                self.schedule_delivery(session);
            }
        }
        Ok(())
    }
}

fn active_grant(record: &PortableLink) -> Option<QueueItemId> {
    if record.linked
        && record.link.watch == RequestWatch::FollowUp
        && !record.link.paused
        && !record.link.merged
        && record.viewer.is_some()
    {
        record.position.grant
    } else {
        None
    }
}

fn source_name(record: &PortableLink) -> &'static str {
    match record.link.request.host_kind {
        GitHostKind::Github => "Pull request",
        GitHostKind::Gitlab => "Merge request",
    }
}

fn fingerprint(
    record: &PortableLink,
    destination: &WebhookTarget,
    message: QueueItemId,
    body: &FreeFormText<2048>,
) -> Sha256Hex {
    digest_canonical_json(&serde_json::json!([
        record.position.grant,
        record.viewer,
        record.link.request,
        destination,
        message,
        body
    ]))
    .expect("bounded request data and a typed destination canonicalize")
}

fn internal(error: SessionSendError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
