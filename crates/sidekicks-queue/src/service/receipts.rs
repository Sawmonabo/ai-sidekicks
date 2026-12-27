//! Bind a send to the request as accepted. The stored queue body is
//! insufficient for comparison after skill expansion, editing or retry.

use serde::Serialize;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::queue::{AgentQueueItemCreateRequest, PlanMessage};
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
pub(super) enum LeadRequest<'a> {
    /// The exact input the person accepted.
    Message(&'a AgentQueueItemCreateRequest, &'a DeviceId, MessageSource),
    /// A plan verdict, independent of generated transcript pointers.
    Plan(&'a PlanMessage, &'a DeviceId),
    /// The requested review target.
    Review(SessionReviewTarget),
    /// The session and key identify a queued compaction.
    Compaction,
}

/// One queue key and the request it identifies. Helper and limit
/// continuations have their own routing and never authorize a lead retry.
#[derive(Clone)]
pub(crate) struct SendKey {
    /// The sender's session-scoped key.
    pub(crate) id: ClientUuid,
    /// The original request, before any mutable admission work.
    pub(crate) digest: Option<Sha256Hex>,
}

impl SendKey {
    /// Identify the original action without persisting a second copy of the message.
    pub(super) fn lead(id: ClientUuid, request: LeadRequest<'_>) -> Self {
        let digest = digest_canonical_json(&serde_json::json!(request))
            .expect("a typed lead request has bounded nesting");
        Self {
            id,
            digest: Some(digest),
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
        let key = self.clone();
        pool.read(ReadLength::Short, move |reader| {
            let Some((item, digest)) = QueueItemReader::new(reader).receipt(&session, &key.id)?
            else {
                return Ok(None);
            };
            if digest.as_deref() != key.digest.as_ref().map(Sha256Hex::as_str)
                || (key.digest.is_some() && item.child_handle.is_some() != child)
            {
                return Err(queue_item_not_found(item.id).into());
            }
            Ok(Some(item))
        })
        .await
    }
}
