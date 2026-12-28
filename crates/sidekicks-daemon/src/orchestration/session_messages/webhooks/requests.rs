//! A follow-up belongs to one opt-in, original hosting viewer and receiving session.
//! The queue's first event holds the receipt. The link owns the delivery cursor.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::git::hosting::GitHostKind;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageKind, SessionMessageState};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::{
    active_credential_guard, check_sign_in, current_account_guard, select_current_account,
};
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::session_messages::EventGrant;
use sidekicks_provider::port::session_message_reading_publisher::EventHandoff;
use sidekicks_session::messaging::paused_queue::{
    MessageSource, attempt_statement, event_queue_full, pending_requests,
};
use sidekicks_session::queue_store::{session_takes_messages, session_takes_messages_statement};
use sidekicks_session::run::agent::lead_binding_guard;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::ownership::{admit, writable, writable_statement};
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::git::links::{self, PortableLink};

use super::super::states::SendContext;
use super::{Destination, SessionMessageService, SessionSendError};
use crate::ipc::handlers::repo::actions::watch;
use crate::orchestration::session_directory::SessionDirectory;

impl SessionMessageService {
    /// Only a confirmed missing sign-in suspends the watch. Busy sessions and incomplete
    /// transitions retain their current state and retry through the existing worker.
    pub(crate) async fn request_account_available(
        &self,
        session: SessionId,
    ) -> Result<Option<bool>, HandlerError> {
        let directory = Arc::clone(&self.directory);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                match request_guards(&snapshot, &directory, session) {
                    Ok(guards) => Ok(Some(guards.is_some())),
                    Err(SessionSendError::RequestRefresh(_)) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await
            .map_err(internal)
    }

    /// Atomically advance the watched request with its queue entry. A changed link, recipient
    /// or ownership decision refuses the whole write, leaving the worker's cursor unchanged.
    pub(crate) async fn request_update(
        self: &Arc<Self>,
        session: SessionId,
        previous: &PortableLink,
        updated: &PortableLink,
        text: String,
    ) -> Result<(), HandlerError> {
        let Some(id) = previous.watch_grant() else {
            return Err(HandlerError::Canceled);
        };
        if previous.link.paused
            || updated.link.paused
            || updated.watch_grant() != Some(id)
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
        let mut guards = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if read_session_state(&snapshot, &session)? != Some(SessionState::Active)
                    || event_queue_full(&snapshot, session, grant)?
                {
                    return Err(SessionSendError::Denied);
                }
                request_guards(&snapshot, &directory, session)?.ok_or_else(defer)
            })
            .await
            .map_err(internal)?;
        let message = QueueItemId::try_from(mint_uuid_v7()).expect("a minted message id");
        let binding = fingerprint(updated, session, message, &body);
        guards.push(links::replace(session, previous, updated));
        if self.stop.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        self.enqueue_event(
            session,
            (None, guards),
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
    ) -> Result<Option<Vec<WriteStatement>>, SessionSendError> {
        let session = context.target_session_id;
        let Some(record) = self.current_watch(session, grant).await? else {
            return Ok(None);
        };
        if record.link.paused {
            return Err(defer());
        }
        let actions = self
            .request_actions
            .get()
            .and_then(Weak::upgrade)
            .ok_or(SessionSendError::RequestRefresh(HandlerError::Canceled))?;
        // Keep the host refresh out of the inline state of every message delivery.
        let Some(verified) = self
            .stop
            .run_until_cancelled(Box::pin(watch::verify(&actions, session, &record)))
            .await
        else {
            return Err(SessionSendError::RequestRefresh(HandlerError::Canceled));
        };
        if !verified.map_err(SessionSendError::RequestRefresh)? {
            return Ok(None);
        }
        let directory = Arc::clone(&self.directory);
        let source = context.source;
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(held) = directory.delivery_head(&snapshot, session)?.next else {
                    return Ok(None);
                };
                let send = &held.send;
                if held.source != source
                    || held.attempts != 0
                    || send.message_id != message.to_string()
                {
                    return Ok(None);
                }
                let Some(SessionMessageKind::RequestUpdate {
                    request,
                    body,
                    binding,
                }) = &send.content
                else {
                    return Ok(None);
                };
                let writes = if let Some(opened) = handoff {
                    // Account switches can change both home and native reference. A mismatch
                    // before input reaches the provider leaves the original item unsent.
                    let destination =
                        Destination::read(&snapshot, &directory, session)?.ok_or_else(defer)?;
                    if opened.account_id != destination.target.payer
                        || opened.native != destination.native
                    {
                        return Err(defer());
                    }
                    let mut writes = destination.guards;
                    writes.push(writable_statement(session));
                    writes.push(attempt_statement(&held, true, Some(&destination.target)));
                    writes
                } else {
                    request_guards(&snapshot, &directory, session)?.ok_or_else(defer)?;
                    Vec::new()
                };
                Ok((writable(&snapshot, session)?
                    && read_session_state(&snapshot, &session)? == Some(SessionState::Active)
                    && send.target_session_id == session
                    && send.source_session_id == source.address()
                    && send.sender_origin == source.origin()
                    && send.source_name == source_name(&record)
                    && send.receiver_conversation.is_none()
                    && send.state == SessionMessageState::Queued
                    && request == &record.link.request
                    && *binding == fingerprint(&record, session, message, body))
                .then_some(writes))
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
                links::current_watch(reader, session, grant).map_err(SessionSendError::from)
            })
            .await
    }

    // A successful host refresh itself wakes the worker. Do not immediately repeat a
    // refused pre-dispatch attempt when a provider is changing account or starting up.
    pub(in crate::orchestration::session_messages) fn defer_request(&self, session: SessionId) {
        let Some(service) = self.own.upgrade() else {
            return;
        };
        if !lock(&self.waiting_for_writer).insert(session) {
            return;
        }
        tokio::spawn(async move {
            let retry = service
                .stop
                .run_until_cancelled(tokio::time::sleep(std::time::Duration::from_secs(10)))
                .await
                .is_some();
            lock(&service.waiting_for_writer).remove(&session);
            if retry {
                service.schedule_delivery(session);
            }
        });
    }

    /// Reconcile held updates even when the session is paused or the last watch was removed.
    /// Return true to schedule another attempt even after the last active lease is gone.
    pub(crate) async fn withdraw_stale_requests(self: &Arc<Self>) -> bool {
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
                return true;
            }
        };
        let mut retry = false;
        for (session, source) in pending {
            if self.stop.is_cancelled() {
                break;
            }
            if let MessageSource::Event(EventGrant::RequestWatch(grant)) = source
                && let Err(error) = self.reconcile_request(session, grant).await
            {
                retry = true;
                tracing::warn!(
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not reconcile a queued request update"
                );
            }
        }
        retry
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
        let current = self.current_watch(session, grant).await?;
        if current.is_none() {
            self.withdraw_events(session, source).await?;
            self.schedule_delivery(session);
        } else if current.is_some_and(|record| !record.link.paused) {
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

fn defer() -> SessionSendError {
    SessionSendError::RequestRefresh(HandlerError::Canceled)
}

// Validate the chosen account for this transaction only. The driver owns switch timing,
// including a switch which takes effect when it reopens the conversation for the next turn.
fn request_guards(
    reader: &rusqlite::Connection,
    directory: &SessionDirectory,
    session: SessionId,
) -> Result<Option<Vec<WriteStatement>>, SessionSendError> {
    if !session_takes_messages(reader, &session)? {
        return Err(defer());
    }
    let (lead, _) = directory
        .addressed_lead(reader, session)?
        .ok_or_else(defer)?;
    let provider = &lead.lead.binding.provider_name;
    let bound = session_read_bound(&*directory.read_damaged_from_sequence, &session, None);
    let mut guards = vec![
        session_takes_messages_statement(&session),
        lead_binding_guard(&session, lead.sequence, bound),
    ];
    let payer = if let Some(pin) = &lead.lead.binding.provider_account_id {
        pin.clone()
    } else {
        let CurrentProviderAccount::Current(account) = select_current_account(reader, provider)?
        else {
            return Ok(None);
        };
        guards.push(current_account_guard(&account, provider));
        account
    };
    let Some(account) = query_registered_account(reader, &payer)? else {
        return Ok(None);
    };
    if account.provider != *provider
        || check_sign_in(
            account.health.as_ref().map(|health| health.state),
            "Sign in again to receive events.",
        )
        .is_err()
    {
        return Ok(None);
    }
    guards.push(active_credential_guard(
        &payer,
        account.credential_generation,
    ));
    Ok(Some(guards))
}

fn source_name(record: &PortableLink) -> &'static str {
    match record.link.request.host_kind {
        GitHostKind::Github => "Pull request",
        GitHostKind::Gitlab => "Merge request",
    }
}

fn fingerprint(
    record: &PortableLink,
    session: SessionId,
    message: QueueItemId,
    body: &FreeFormText<2048>,
) -> Sha256Hex {
    digest_canonical_json(&serde_json::json!([
        record.position.grant,
        record.viewer,
        record.link.request,
        session,
        message,
        body
    ]))
    .expect("bounded request data and a typed destination canonicalize")
}

fn internal(error: SessionSendError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
