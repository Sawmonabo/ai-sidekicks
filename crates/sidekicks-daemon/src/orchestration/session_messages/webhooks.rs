//! Webhook subscriptions and watched requests share an external event route. Order grant
//! changes with receipt insertion, pause, recovery, withdrawal and handoff.

mod admission;
mod requests;

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::session::controls::methods::{
    SessionAcknowledgment, SessionWebhookCreateRequest, SessionWebhookCreateResponse,
    SessionWebhookListResponse, SessionWebhookRevokeRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionWebhookId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::workflow::definition::builder::WorkflowWebhookToken;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::{active_credential_guard, check_sign_in};
use sidekicks_provider::driver::session_messages::EventGrant;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_session::messaging::paused_queue::PausedMessages;
use sidekicks_session::messaging::webhooks::{MAX_SUBSCRIPTIONS, Subscription, WebhookTarget};
use sidekicks_session::queue_store::{session_takes_messages, session_takes_messages_statement};
use sidekicks_session::run::agent::lead_binding_guard;
use sidekicks_session::run::stored_leg::{
    BindingMatch, runtime_payer_guard, selected_binding_guard,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workflow::triggers::WebhookDigest;
use tokio_util::sync::CancellationToken;

use super::SessionMessageService;
use super::send::SessionSendError;
use crate::orchestration::session_directory::SessionDirectory;

struct Destination {
    target: WebhookTarget,
    native: String,
    guards: Vec<WriteStatement>,
}

impl Destination {
    // Read all parts of a grant in one snapshot. A session with no known conversation
    // cannot authorize whichever conversation or account might be chosen later.
    fn read(
        reader: &rusqlite::Connection,
        directory: &SessionDirectory,
        session: SessionId,
    ) -> Result<Option<Self>, SessionSendError> {
        if !session_takes_messages(reader, &session)? {
            return Ok(None);
        }
        let Some((lead, conversation)) = directory.addressed_lead(reader, session)? else {
            return Ok(None);
        };
        let Some(leg) = lead.binding else {
            return Ok(None);
        };
        let Some(native) = leg.resume_handle.clone() else {
            return Ok(None);
        };
        let payer = leg.spawn_config.provider_account_id.clone();
        let Some(account) = query_registered_account(reader, &payer)? else {
            return Ok(None);
        };
        if account.provider != leg.provider_name
            || account.provider != lead.lead.binding.provider_name
            || lead
                .lead
                .binding
                .provider_account_id
                .as_ref()
                .is_some_and(|pin| pin != &payer)
            || check_sign_in(
                account.health.as_ref().map(|h| h.state),
                "Sign in again to receive events.",
            )
            .is_err()
        {
            return Ok(None);
        }
        let generation = account.credential_generation;
        let bound = session_read_bound(&*directory.read_damaged_from_sequence, &session, None);
        let guards = vec![
            session_takes_messages_statement(&session),
            lead_binding_guard(&session, lead.sequence, bound),
            runtime_payer_guard(&session, &lead.lead, bound, true, Some((&leg.id, &payer))),
            selected_binding_guard(&session, &lead.lead, bound, &leg, BindingMatch::Destination),
            active_credential_guard(&payer, generation),
        ];
        Ok(Some(Self {
            target: WebhookTarget {
                provider: account.provider,
                payer,
                generation,
                conversation,
            },
            guards,
            native,
        }))
    }
}

impl SessionMessageService {
    /// Read the public grants with their availability for the current conversation.
    pub(crate) async fn list_webhooks(
        &self,
        session_id: SessionId,
    ) -> Result<SessionWebhookListResponse, SessionSendError> {
        let directory = Arc::clone(&self.directory);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if !session_exists(&snapshot, &session_id)? {
                    return Err(session_not_found(&session_id).into());
                }
                let grants = Subscription::list(&snapshot, session_id)?;
                let current = if grants.is_empty() {
                    None
                } else {
                    Destination::read(&snapshot, &directory, session_id)?
                };
                let subscriptions = grants
                    .into_iter()
                    .map(|grant| grant.visible(current.as_ref().map(|d| &d.target)))
                    .collect();
                Ok(SessionWebhookListResponse {
                    session_id,
                    subscriptions,
                })
            })
            .await
    }

    /// Issue a credential once and commit only the verifier under the current receiver.
    pub(crate) async fn create_webhook(
        &self,
        request: SessionWebhookCreateRequest,
        cancel: CancellationToken,
    ) -> Result<SessionWebhookCreateResponse, SessionSendError> {
        let session_id = request.session_id;
        if request.source.as_str().chars().any(char::is_control)
            || request
                .events
                .as_slice()
                .iter()
                .any(|name| !valid_event(name.as_str()))
        {
            return Err(SessionSendError::Refused(
                "Use a single line for the source. Event names can contain letters, numbers, \
                 dots, dashes, colons and underscores."
                    .into(),
            ));
        }
        let _hold = self.deliveries.acquire(session_id).await;
        let directory = Arc::clone(&self.directory);
        let mut dest = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if !session_exists(&snapshot, &session_id)? {
                    return Err(session_not_found(&session_id).into());
                }
                if Subscription::list(&snapshot, session_id)?.len() >= MAX_SUBSCRIPTIONS {
                    return Err(SessionSendError::Refused(
                        "Remove a webhook before adding another.".into(),
                    ));
                }
                Destination::read(&snapshot, &directory, session_id)?.ok_or_else(|| {
                    SessionSendError::Refused(
                        "Open a conversation with a signed-in account before adding a webhook."
                            .into(),
                    )
                })
            })
            .await?;
        self.require_writer(session_id).await?;
        let (raw, digest) = WebhookDigest::issue().map_err(SessionSendError::Internal)?;
        let token = WorkflowWebhookToken::new(raw).ok_or(SessionSendError::Denied)?;
        let grant = Subscription {
            id: SessionWebhookId::try_from(mint_uuid_v7()).expect("a minted webhook id"),
            session: session_id,
            digest: digest.stored(),
            source: request.source,
            events: request.events,
            target: dest.target,
        };
        dest.guards.push(
            grant
                .insert()
                .map_err(|e| SessionSendError::Internal(Box::new(e)))?,
        );
        if self.stop.is_cancelled() || cancel.is_cancelled() {
            return Err(SessionSendError::Denied);
        }
        self.writer
            .write(dest.guards)
            .await
            .map_err(SessionMessagingError::from)?;
        self.list_feed.webhooks_changed(session_id);
        let current = grant.target.clone();
        Ok(SessionWebhookCreateResponse {
            session_id,
            subscription: grant.visible(Some(&current)),
            token,
        })
    }

    /// Revoke before another queued delivery can proceed. A repeat is harmless.
    pub(crate) async fn revoke_webhook(
        &self,
        request: SessionWebhookRevokeRequest,
        cancel: CancellationToken,
    ) -> Result<SessionAcknowledgment, SessionSendError> {
        let SessionWebhookRevokeRequest {
            session_id,
            subscription_id,
        } = request;
        let _hold = self.deliveries.acquire(session_id).await;
        let exists = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                if !session_exists(reader, &session_id)? {
                    return Err(SessionSendError::from(session_not_found(&session_id)));
                }
                Ok(Subscription::read(reader, subscription_id)?
                    .is_some_and(|g| g.session == session_id))
            })
            .await?;
        if exists {
            if self.stop.is_cancelled() || cancel.is_cancelled() {
                return Err(SessionSendError::Denied);
            }
            self.withdraw_events(session_id, EventGrant::Webhook(subscription_id))
                .await?;
            self.list_feed.webhooks_changed(session_id);
            self.schedule_delivery(session_id);
        }
        Ok(SessionAcknowledgment { session_id })
    }

    pub(super) fn schedule_delivery(&self, target: SessionId) {
        let Some(service) = self.own.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            if !service.stop.is_cancelled()
                && let Err(error) = service.resume(target).await
            {
                tracing::warn!(
                    session_id = %target,
                    error = &RedactedError::new(error.as_ref()) as &(dyn Error + 'static),
                    "could not drain queued session events"
                );
            }
        });
    }
}

fn valid_event(name: &str) -> bool {
    name.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
        && name.bytes().any(|byte| byte.is_ascii_alphanumeric())
}
