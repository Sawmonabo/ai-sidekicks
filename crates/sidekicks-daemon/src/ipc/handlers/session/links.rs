//! The person's session link verbs: `session.link.add` and `session.link.remove` for a `related`
//! link, and `session.relatedSession.subscribe`, a session's ranked related list, live. The
//! subscription's first emission is the whole list, read before the call is answered, and each
//! later one the whole list again once the ranking says it may read differently; a slow reader
//! is sent only the newest list.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::{
    SessionLinkAdd, SessionLinkRemove, SessionLinkRequest, SessionRelatedListUpdate,
    SessionRelatedSessionSubscribe, SessionRelatedSessionSubscribeRequest,
};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::{LatestValueFeed, LatestValueOutlet};
use sidekicks_session::links::service::SessionLinkService;
use sidekicks_session::related::ranking::SessionRelatedRanking;

/// Registers the two link verbs and `session.relatedSession.subscribe`, each refusing by the codes
/// its method lists, a refused subscription leaving nothing open. Fails the start when a method is
/// already registered.
pub(crate) fn register_session_links(
    registry: &mut MethodRegistryBuilder,
    links: Arc<SessionLinkService>,
    ranking: Arc<SessionRelatedRanking>,
) -> Result<(), RegistrationError> {
    let adding = Arc::clone(&links);
    registry.register::<SessionLinkAdd, _>(
        move |request: SessionLinkRequest, _context: HandlerContext| {
            let links = Arc::clone(&adding);
            async move {
                links.add(&request).await?;
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    let removing = links;
    registry.register::<SessionLinkRemove, _>(
        move |request: SessionLinkRequest, _context: HandlerContext| {
            let links = Arc::clone(&removing);
            async move {
                links.remove(&request).await?;
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    registry.register_subscription::<SessionRelatedSessionSubscribe, _>(
        move |request: SessionRelatedSessionSubscribeRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let ranking = Arc::clone(&ranking);
            async move {
                let feed = LatestValueFeed::open(|outlet| {
                    follow_related_list(ranking, request.session_id, outlet)
                })
                .await?;
                let feed: Box<dyn Feed<Emission = SessionRelatedListUpdate>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

/// Sends `session_id`'s list through `outlet` now, then again each time the ranking raises the
/// list's count, until the returned detach runs. The first read's failure is the subscribe call's;
/// a later one ends the stream with that failure, a refusal or a fault, and the read pool closing
/// under the daemon's stop ends it finished.
async fn follow_related_list(
    ranking: Arc<SessionRelatedRanking>,
    session_id: SessionId,
    outlet: LatestValueOutlet<SessionRelatedListUpdate>,
) -> Result<impl FnOnce() + Send, HandlerError> {
    // Taken before the first read, so a raise while it reads makes one more read, never a miss.
    let mut count = ranking.follow(&session_id);
    outlet.send(ranking.read(session_id).await?);
    let following = tokio::spawn(async move {
        while count.changed().await.is_ok() {
            match ranking.read(session_id).await {
                Ok(list) => outlet.send(list),
                Err(failure) if failure.is_pool_closed() => return,
                Err(failure) => {
                    outlet.fail(failure.into());
                    return;
                }
            }
        }
    });
    Ok(move || following.abort())
}
