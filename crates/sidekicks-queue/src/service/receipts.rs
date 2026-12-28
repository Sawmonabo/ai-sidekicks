//! Bind a send to the request as accepted. The stored queue body is
//! insufficient for comparison after skill expansion, editing or retry.

use serde::Serialize;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::orchestration::AgentRunCreateRequest;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::children::AgentChildRunSteerRequest;
use sidekicks_contracts::run::queue::{AgentQueueItemCreateRequest, PlanMessage, QueueItemId};
use sidekicks_contracts::session::controls::methods::SessionReviewTarget;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::error::QueueError;
use crate::refusals::queue_item_not_found;

/// A restore may only promote its own edit, even if another device sent the same words.
#[derive(Clone, Copy, Serialize)]
pub(super) enum MessageSource {
    /// The person sent, edited or retried a message.
    Person,
    /// The release of an undo hold sent this edit.
    Undo,
}

/// A queued review, plan or compaction can itself be retried through the
/// message API. Preserve the original method even when the resulting body agrees.
#[derive(Serialize)]
pub(super) enum SendRequest<'a> {
    /// The exact input the person accepted.
    Message(&'a AgentQueueItemCreateRequest, &'a DeviceId, MessageSource),
    /// The original helper, including when its parent takes the follow-up.
    Steer(&'a AgentChildRunSteerRequest, &'a DeviceId, bool),
    /// A device opening a new helper run.
    Start(&'a AgentRunCreateRequest, &'a DeviceId),
    /// A plan verdict, independent of generated transcript pointers.
    Plan(&'a PlanMessage, &'a DeviceId),
    /// The requested review target.
    Review(SessionReviewTarget),
    /// The session and key identify a queued compaction.
    Compaction,
}

impl SendRequest<'_> {
    fn digest(self) -> Sha256Hex {
        // Only the outer client UUID is case-insensitive. Payloads, device
        // identities and any identifiers nested in a message remain exact.
        let value = match self {
            Self::Message(request, device, source) => {
                let mut request = request.clone();
                request.client_idempotency_key = request.client_idempotency_key.receipt_key();
                serde_json::json!(SendRequest::Message(&request, device, source))
            }
            Self::Steer(request, device, release) => {
                let mut request = request.clone();
                request.client_idempotency_key = request.client_idempotency_key.receipt_key();
                serde_json::json!(SendRequest::Steer(&request, device, release))
            }
            Self::Start(request, device) => {
                let mut request = request.clone();
                let key = match &mut request {
                    AgentRunCreateRequest::Agent(request) => &mut request.client_idempotency_key,
                    AgentRunCreateRequest::Definition(request) => {
                        &mut request.client_idempotency_key
                    }
                };
                *key = key.receipt_key();
                serde_json::json!(SendRequest::Start(&request, device))
            }
            Self::Plan(..) | Self::Review(_) | Self::Compaction => serde_json::json!(self),
        };
        digest_canonical_json(&value).expect("a typed send request has bounded nesting")
    }
}

/// One queue key and the request it identifies, independent of the final route.
#[derive(Clone)]
pub(crate) struct SendKey {
    /// The sender's session-scoped key.
    pub(crate) id: ClientUuid,
    /// The original request, before any mutable admission work.
    pub(crate) digest: Option<Sha256Hex>,
}

impl SendKey {
    /// Both admission and receipt lookup identify the original message before expansion.
    pub(super) fn message(
        request: &AgentQueueItemCreateRequest,
        device: &DeviceId,
        source: MessageSource,
    ) -> Self {
        Self::new(
            request.client_idempotency_key.clone(),
            SendRequest::Message(request, device, source),
        )
    }

    /// Identify the original action without persisting a second copy of the message.
    pub(super) fn new(id: ClientUuid, request: SendRequest<'_>) -> Self {
        Self {
            id,
            digest: Some(request.digest()),
        }
    }

    /// A keyed action outside the lead request methods.
    pub(super) fn internal(id: ClientUuid) -> Self {
        Self { id, digest: None }
    }

    /// Check the same receipt before admission, after the session lock and
    /// on a competing insert. A different request cannot claim this outcome.
    pub(crate) async fn read(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
    ) -> Result<Option<QueueItemRecord>, QueueError> {
        self.read_for(pool, session, false).await
    }

    /// Only the original queue can claim a request digest. A helper's direct
    /// send can never take the receipt of a lead action with the same key.
    pub(crate) async fn read_for(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        child: bool,
    ) -> Result<Option<QueueItemRecord>, QueueError> {
        self.match_request(pool, session, Some(child)).await
    }

    // A steer can be routed through the parent lead or through a helper.
    pub(super) async fn match_request(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        child: Option<bool>,
    ) -> Result<Option<QueueItemRecord>, QueueError> {
        let key = self.clone();
        pool.read(ReadLength::Short, move |reader| {
            // A conflict can name only the caller's input, never the other request's item.
            let mismatch = || {
                queue_item_not_found(
                    QueueItemId::new(key.id.as_str()).expect("a client UUID is a queue id"),
                )
            };
            let Some((item, digest)) = QueueItemReader::new(reader).receipt(&session, &key.id)?
            else {
                if sidekicks_session::messaging::receipts::addressed(reader, session, &key.id)?
                    || sidekicks_session::checkpoints::resends::reserved(
                        reader,
                        session,
                        &key.id,
                        key.digest.as_ref(),
                    )?
                {
                    return Err(mismatch().into());
                }
                return Ok(None);
            };
            if digest.as_deref() != key.digest.as_ref().map(Sha256Hex::as_str)
                || (key.digest.is_some()
                    && child.is_some_and(|child| item.child_handle.is_some() != child))
            {
                return Err(mismatch().into());
            }
            Ok(Some(item))
        })
        .await
    }
}

impl super::RunQueue {
    /// Read the exact steer under its original device and child, regardless of delivery route.
    pub async fn steer_receipt(
        &self,
        request: &AgentChildRunSteerRequest,
        device: &DeviceId,
    ) -> Result<Option<QueueItemId>, QueueError> {
        let key = SendKey::new(
            request.client_idempotency_key.clone(),
            SendRequest::Steer(request, device, false),
        );
        Ok(key
            .match_request(&self.pool, request.session_id, None)
            .await?
            .map(|item| item.id))
    }

    /// Look up a person's lead send in any state, refusing a different request or device.
    pub async fn message_receipt(
        &self,
        request: &AgentQueueItemCreateRequest,
        device: &DeviceId,
    ) -> Result<Option<QueueItemId>, QueueError> {
        let key = SendKey::message(request, device, MessageSource::Person);
        Ok(key
            .read(&self.pool, request.session_id)
            .await?
            .map(|item| item.id))
    }

    /// Bind an addressed submission to the same unexpanded request and device as a lead send.
    pub fn addressed_digest(request: &AgentQueueItemCreateRequest, device: &DeviceId) -> Sha256Hex {
        SendRequest::Message(request, device, MessageSource::Person).digest()
    }
}
