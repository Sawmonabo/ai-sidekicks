//! The session's context reading, file warnings, inboxes and tags change independently. Reopening
//! the stream replaces the lists even if the provider has no usage to report.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, StreamExt as _};
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::session::controls::methods::SessionAddressedRequest;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionContextReading, SessionContextSubscribe, SessionContextUpdate,
};
use sidekicks_contracts::session::methods::SessionAddresses;
use sidekicks_contracts::wire::True;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::addresses::SessionInboxAddresses;
use sidekicks_session::readings::context::{ContextReadings, UsageFileFollow};
use sidekicks_session::tags::{SessionTagFollow, SessionTagService};
use sidekicks_std::keyed_wait::KeyedWaits;

/// Registers `session.context.subscribe`, refusing missing sessions before following inboxes.
/// Fails startup if the method is already registered.
pub(crate) fn register_context_subscribe(
    registry: &mut MethodRegistryBuilder,
    readings: Arc<ContextReadings>,
    addresses: Arc<SessionInboxAddresses>,
    tags: Arc<SessionTagService>,
    receipts: KeyedWaits<SessionId, ()>,
    queue: Arc<RunQueue>,
) -> Result<(), RegistrationError> {
    registry.register_subscription::<SessionContextSubscribe, _>(
        move |request: SessionAddressedRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let readings = Arc::clone(&readings);
            let addresses = Arc::clone(&addresses);
            let tags = Arc::clone(&tags);
            let receipts = receipts.clone();
            let queue = Arc::clone(&queue);
            async move {
                let session_id = request.session_id;
                let context = LatestValueFeed::open(|outlet| async {
                    Ok(readings.follow(session_id, outlet).await?)
                })
                .await?;
                let feed = SessionContextFeed {
                    session_id,
                    quota: stream::once(async {})
                        .chain(queue.quota_changes(session_id))
                        .boxed(),
                    queue,
                    context,
                    changes: addresses.changes(session_id),
                    addresses,
                    previous: None,
                    tags: tags.follow(session_id),
                    costs: stream::once(async {})
                        .chain(receipts.follow(session_id))
                        .boxed(),
                    usage_files: readings.follow_usage_files(session_id),
                    needs_tags: true,
                    is_opening: true,
                };
                let feed: Box<dyn Feed<Emission = SessionContextUpdate>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

struct SessionContextFeed<Detach: FnOnce() + Send> {
    session_id: SessionId,
    context: LatestValueFeed<SessionContextReading, Detach>,
    changes: BoxStream<'static, ()>,
    addresses: Arc<SessionInboxAddresses>,
    previous: Option<SessionAddresses>,
    is_opening: bool,
    tags: SessionTagFollow,
    queue: Arc<RunQueue>,
    quota: BoxStream<'static, ()>,
    costs: BoxStream<'static, ()>,
    usage_files: UsageFileFollow,
    needs_tags: bool,
}

impl<Detach: FnOnce() + Send> Feed for SessionContextFeed<Detach> {
    type Emission = SessionContextUpdate;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            loop {
                if gate.ready().await.is_err() {
                    return Ok(None);
                }
                let reading = self.context.next(gate);
                let ready = if self.is_opening {
                    // An already closed session ends without an address snapshot.
                    self.is_opening = false;
                    reading.now_or_never()
                } else if self.previous.is_none() {
                    // Even a continuously busy provider must yield the initial snapshot.
                    None
                } else if self.needs_tags {
                    self.needs_tags = false;
                    return Ok(Some(SessionContextUpdate::Tags(self.tags.read().await?)));
                } else {
                    tokio::select! {
                        Ok(file) = self.usage_files.changed() => {
                            return Ok(Some(SessionContextUpdate::UnreadableUsageFile(file)));
                        },
                        () = self.tags.changed() => {
                            return Ok(Some(SessionContextUpdate::Tags(self.tags.read().await?)));
                        },
                        Some(()) = self.quota.next() => {
                            return Ok(Some(SessionContextUpdate::QuotaContinuation(
                                self.queue.pending_quota(self.session_id),
                            )));
                        },
                        Some(()) = self.costs.next() => {
                            return Ok(Some(SessionContextUpdate::CostChanged(True::default())));
                        },
                        value = reading => Some(value),
                        Some(()) = self.changes.next() => None,
                    }
                };
                if let Some(value) = ready {
                    return Ok(value?.map(SessionContextUpdate::Reading));
                }
                let current = self.addresses.addresses_of(&self.session_id);
                if self.previous.as_ref() != Some(&current) {
                    self.previous = Some(current.clone());
                    return Ok(Some(SessionContextUpdate::Addresses(current)));
                }
            }
        }
        .boxed()
    }
}
