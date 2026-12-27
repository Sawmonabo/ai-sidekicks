//! The local transport owns the selection. Pass only the requested operation
//! over its authenticated channel. Each leg keeps its own ids and flow control.

use futures::future::{BoxFuture, Either, ready};
use futures::{FutureExt as _, StreamExt as _};
use sidekicks_client::error::{ClientError, LinkFault};
use sidekicks_client::transport::json_rpc::{RawReply, RawRequest};
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_client::untyped_call::wire_error;
use sidekicks_contracts::jsonrpc::message::MachineRoute;
use sidekicks_contracts::machine::registration::MACHINE_METHOD_DESCRIPTORS;
use sidekicks_contracts::method::{MethodDescriptor, ProcedureType};
use sidekicks_contracts::preview::page_host::PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS;
use sidekicks_contracts::session::peer::SESSION_PEER_METHOD_DESCRIPTORS;
use sidekicks_ipc::registry::{
    DispatchError, EncodedFeed, EncodedValue, HandlerContext, Reply, Request,
};
use sidekicks_ipc::stream::feed::SendGate;
use tokio_util::sync::CancellationToken;

use super::{State, View};

struct Stream {
    remote: Subscription<RawReply>,
    stop: CancellationToken,
}

fn eligible(method: &str) -> bool {
    // Identity, discovery, service lifecycle and connection controls always
    // have a local owner. Internal session messages have no desktop caller.
    !matches!(
        method.split('.').next(),
        Some("account" | "connection" | "controlPlane" | "device" | "relay" | "channel")
    ) && !method.starts_with("$/")
        && !method.starts_with("machine.connection.")
        && !matches!(
            method,
            "provider.hook.call"
                | "attention.banner.settle"
                | "preview.screencast.subscribe"
                | "daemon.stop"
                | "daemon.flush"
                | "daemon.restart"
                | "daemon.ping"
                | "daemon.idleRestart.subscribe"
        )
        && !SESSION_PEER_METHOD_DESCRIPTORS
            .methods
            .iter()
            .chain(PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS.methods)
            .chain(MACHINE_METHOD_DESCRIPTORS.methods)
            .any(|entry| entry.method == method)
}

pub(super) fn dispatch(
    view: &View,
    route: MachineRoute,
    descriptor: &'static MethodDescriptor,
    request: Request,
    context: HandlerContext,
) -> BoxFuture<'static, Result<Reply, DispatchError>> {
    let method = descriptor.method;
    if !eligible(method) {
        return ready(Err(DispatchError::MethodNotFound)).boxed();
    }
    let status = view.client.status.borrow();
    if status.generation != route.generation.get() || !matches!(status.state, State::Connected(_)) {
        return ready(Err(failure(&ClientError::not_connected(LinkFault::Closed)))).boxed();
    }
    if context.cancellation.is_cancelled() || view.stop.is_cancelled() {
        return ready(Err(DispatchError::Canceled)).boxed();
    }
    let request = RawRequest {
        descriptor,
        params: request.params,
        attachments: request.attachments,
    };
    let rpc = &view.client.rpc;
    let stop = view.stop.clone();
    // Register synchronously while this generation is current. In particular,
    // shell writes must be issued in admission order even past the slot cap.
    if descriptor.procedure_type == ProcedureType::Subscription {
        let open = rpc.subscribe_raw_current(request);
        return async move {
            let (ack, remote) = tokio::select! {
                biased;
                ()=stop.cancelled()=>return Err(DispatchError::Canceled),
                ()=context.cancellation.cancelled()=>return Err(DispatchError::Canceled),
                result=open=>result.map_err(|error|failure(&error))?,
            };
            Ok(Reply::Subscription {
                method,
                subscription_id: remote.subscription_id(),
                acknowledgment: encode(ack),
                feed: Box::new(Stream { remote, stop }),
            })
        }
        .boxed();
    }
    let cancel = context.cancellation.child_token();
    let answer = if route.current_link_only {
        Either::Left(rpc.call_raw_current(request, &cancel))
    } else {
        Either::Right(rpc.call_raw(request, &cancel))
    };
    async move {
        tokio::pin!(answer);
        let result = tokio::select! {
            biased;
            ()=stop.cancelled()=>{
                cancel.cancel();
                answer.await
            }
            result=&mut answer=>result,
        };
        result
            .map(|reply| Reply::Result(encode(reply)))
            .map_err(|error| failure(&error))
    }
    .boxed()
}

impl EncodedFeed for Stream {
    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<EncodedValue>, DispatchError>> {
        async move {
            tokio::select! {
                biased;
                ()=self.stop.cancelled()=>Ok(None),
                reply=async {
                    gate.ready().await.ok()?;
                    self.remote.next().await
                }=> reply.transpose().map(|item| item.map(encode)).map_err(|error|failure(&error)),
            }
        }
        .boxed()
    }
}

fn encode(reply: RawReply) -> EncodedValue {
    EncodedValue {
        json: reply.json.get().as_bytes().to_vec(),
        attachments: reply.attachments,
    }
}

fn failure(error: &ClientError) -> DispatchError {
    match error {
        ClientError::Canceled => DispatchError::Canceled,
        ClientError::Remote(_) | ClientError::Unavailable { .. } => {
            DispatchError::Remote(Box::new(wire_error(error)))
        }
        _ => DispatchError::Internal("The selected machine could not complete the request".into()),
    }
}
