//! Signaling stays on the authenticated connection, including ICE restarts after cut-over.
//! Each subscription names one generation. It owns no second queue of candidate changes.

use futures::{FutureExt as _, StreamExt as _};
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_client::transport::link::Link;
use sidekicks_contracts::channel::direct_path::{
    ChannelDirectPathCandidateAdd, ChannelDirectPathCandidateAddRequest, ChannelDirectPathSubscribe,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistry, MethodRegistryBuilder};
use sidekicks_ipc::stream::latest_value::watch_values;
use tokio::sync::{mpsc, oneshot, watch};

use super::{Command, LocalOffer};

/// Only the forwarded reader installs these handlers. Their sender belongs to the same
/// authenticated peer for the reader's lifetime, independently of any later connections.
pub(crate) fn methods(commands: mpsc::Sender<Command>) -> MethodRegistry {
    let mut registry = MethodRegistryBuilder::new();
    let offers = commands.clone();
    registry
        .register_subscription::<ChannelDirectPathSubscribe, _>(move |request, _, id| {
            let offers = offers.clone();
            async move {
                let (reply, answer) = oneshot::channel();
                // Closing either channel ends this connection's subscription.
                if offers
                    .send(Command::Subscribe { id, request, reply })
                    .await
                    .is_err()
                {
                    return Err(HandlerError::Canceled);
                }
                let Ok(answer) = answer.await else {
                    return Err(HandlerError::Canceled);
                };
                let states = answer.map_err(|code| {
                    let message = if code == RefusalCode::ChannelDirectPathAlreadyDirect {
                        "This connection is already using a direct path"
                    } else {
                        "The direct connection offer could not be accepted"
                    };
                    DomainError::new(message, code)
                })?;
                Ok((
                    SubscribeAcknowledgmentResponse {
                        subscription_id: id,
                    },
                    watch_values(states),
                ))
            }
            .boxed()
        })
        .expect("the channel's offer registers once");
    registry
        .register::<ChannelDirectPathCandidateAdd, _>(move |request, context| {
            let commands = commands.clone();
            async move {
                let Some(Ok(())) = context
                    .cancellation
                    .run_until_cancelled(commands.send(Command::Candidate(request)))
                    .await
                else {
                    return Err(HandlerError::Canceled);
                };
                Ok(EmptyPayload {})
            }
            .boxed()
        })
        .expect("the channel's candidate call registers once");
    registry.freeze()
}

/// A computer acting as the device. Losing the setup stream ends signaling alone.
/// A successful cut-over keeps the link and the subscription for future route changes.
pub(in crate::remote) async fn offer(
    commands: mpsc::Sender<Command>,
    client: JsonRpcClient,
    link: &Link,
) {
    let (request, offers) = oneshot::channel();
    if commands.send(Command::Offer(request)).await.is_err() {
        return;
    }
    let Ok(mut offers) = offers.await else {
        return;
    };
    loop {
        let (sequence, request) = {
            let offer = offers.borrow();
            (offer.sequence, offer.request.clone())
        };
        let Ok((ack, mut states)) = client
            .subscribe_on_link::<ChannelDirectPathSubscribe>(&request, link)
            .await
        else {
            return;
        };
        let id = ack.subscription_id;
        let answers = async {
            while let Some(Ok(state)) = states.next().await {
                if commands
                    .send(Command::Answer {
                        sequence,
                        id,
                        state,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        };
        tokio::select! {
            () = commands.closed() => return,
            () = answers => return,
            restart = candidates(&client, link, &mut offers, sequence, id) => {
                if !restart {
                    return;
                }
            }
        }
    }
}

/// Publish additions since the last reading. A new generation needs a fresh subscription
/// and its own complete set, including the candidates on sockets it retained.
async fn candidates(
    client: &JsonRpcClient,
    link: &Link,
    offers: &mut watch::Receiver<LocalOffer>,
    sequence: u64,
    subscription_id: SubscriptionId,
) -> bool {
    let mut previous = Vec::new();
    loop {
        let candidates = {
            let offer = offers.borrow_and_update();
            if offer.sequence != sequence {
                return true;
            }
            offer.candidates.clone()
        };
        for candidate in &candidates {
            if previous.contains(candidate) {
                continue;
            }
            let request = ChannelDirectPathCandidateAddRequest {
                subscription_id,
                candidate: candidate.clone(),
            };
            if client
                .call_on_link::<ChannelDirectPathCandidateAdd>(&request, link)
                .await
                .is_err()
            {
                return false;
            }
        }
        previous = candidates;
        if offers.changed().await.is_err() {
            return false;
        }
    }
}
