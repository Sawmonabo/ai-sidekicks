//! The local transport owns the selection. Pass only the requested operation
//! over its authenticated channel. Each leg keeps its own ids and flow control.

use std::sync::Arc;

use futures::future::{BoxFuture, ready};
use futures::{FutureExt as _, StreamExt as _};
use sidekicks_client::error::{ClientError, LinkFault};
use sidekicks_client::transport::json_rpc::{CallScope, RawReply, RawRequest};
use sidekicks_client::transport::subscription::Subscription;
use sidekicks_client::untyped_call::wire_error;
use sidekicks_contracts::jsonrpc::message::MachineRoute;
use sidekicks_contracts::machine::registration::MACHINE_METHOD_DESCRIPTORS;
use sidekicks_contracts::method::{Method, MethodDescriptor, ProcedureType};
use sidekicks_contracts::preview::methods::{
    PreviewScreencastSaveAcknowledge, PreviewScreencastSubscribe,
};
use sidekicks_contracts::preview::page_host::PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS;
use sidekicks_contracts::preview::page_host::PreviewSaveRead;
use sidekicks_contracts::preview::port::PreviewPortShareSubscribe;
use sidekicks_contracts::session::peer::SESSION_PEER_METHOD_DESCRIPTORS;
use sidekicks_contracts::session::transfer::SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS;
use sidekicks_contracts::session::transfer::blocks::SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS;
use sidekicks_ipc::registry::{
    DispatchError, EncodedFeed, EncodedValue, HandlerContext, Reply, Request, read_params,
};
use sidekicks_ipc::stream::feed::SendGate;
use tokio_util::sync::CancellationToken;

use super::{State, View, saves};

struct Stream {
    remote: Subscription<RawReply>,
    capture: Option<saves::Capture>,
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
        && !method.starts_with("preview.portTunnel.")
        && !matches!(
            method,
            "provider.hook.call"
                | "attention.banner.settle"
                | "preview.screencast.save.read"
                | "daemon.stop"
                | "daemon.flush"
                | "daemon.restart"
                | "daemon.ping"
                | "daemon.idleRestart.subscribe"
        )
        && !SESSION_PEER_METHOD_DESCRIPTORS
            .methods
            .iter()
            .chain(SESSION_TRANSFER_PEER_METHOD_DESCRIPTORS.methods)
            .chain(SESSION_TRANSFER_BLOCK_METHOD_DESCRIPTORS.methods)
            .chain(PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS.methods)
            .chain(MACHINE_METHOD_DESCRIPTORS.methods)
            .any(|entry| entry.method == method)
}

pub(super) fn dispatch(
    view: &Arc<View>,
    route: &MachineRoute,
    descriptor: &'static MethodDescriptor,
    request: Request,
    context: HandlerContext,
) -> BoxFuture<'static, Result<Reply, DispatchError>> {
    let method = descriptor.method;
    if method != PreviewSaveRead::DESCRIPTOR.method && !eligible(method) {
        return ready(Err(DispatchError::MethodNotFound)).boxed();
    }
    let status = view.client.status.borrow();
    if status.generation != route.generation.get() || !matches!(status.state, State::Connected(_)) {
        return ready(Err(failure(&ClientError::not_connected(LinkFault::Closed)))).boxed();
    }
    if context.cancellation.is_cancelled() || view.stop.is_cancelled() {
        return ready(Err(DispatchError::Canceled)).boxed();
    }
    let generation = status.generation;
    if method == PreviewPortShareSubscribe::DESCRIPTOR.method {
        let opened = view
            .ports
            .upgrade()
            .ok_or(DispatchError::Canceled)
            .and_then(|ports| ports.subscribe(view, generation, request));
        return ready(opened).boxed();
    }
    if method == PreviewSaveRead::DESCRIPTOR.method {
        return saves::read(Arc::clone(view), generation, request, context.cancellation).boxed();
    }
    let capture = if method == PreviewScreencastSubscribe::DESCRIPTOR.method {
        match read_params::<PreviewScreencastSubscribe>(
            request.params.as_deref(),
            request.attachments.clone(),
        ) {
            Ok(page) => Some(saves::Capture::new(view, generation, page)),
            Err(error) => return ready(Err(error)).boxed(),
        }
    } else {
        None
    };
    let released = if method == PreviewScreencastSaveAcknowledge::DESCRIPTOR.method {
        match saves::acknowledge(view, generation, &request) {
            Ok(receipt) => Some(receipt),
            Err(error) => return ready(Err(error)).boxed(),
        }
    } else {
        None
    };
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
                feed: Box::new(Stream {
                    remote,
                    capture,
                    stop,
                }),
            })
        }
        .boxed();
    }
    let cancel = context.cancellation.child_token();
    let scope = if route.current_link_only || released.is_some() {
        CallScope::CurrentLink
    } else {
        CallScope::Client
    };
    let answer = rpc.call_raw(scope, request, &cancel);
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
        if result.is_ok()
            && let Some(receipt) = released
        {
            receipt.remove();
        }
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
            let step = async {
                loop {
                    if gate.ready().await.is_err() {
                        return Ok(None);
                    }
                    let Some(reply) = self.remote.next().await else {
                        return Ok(None);
                    };
                    let reply = reply.map_err(|error| failure(&error))?;
                    if let Some(capture) = self.capture.as_mut() {
                        if let Some(item) = capture.consume(reply).await? {
                            return Ok(Some(item));
                        }
                    } else {
                        return Ok(Some(encode(reply)));
                    }
                }
            };
            tokio::select! {
                biased;
                ()=self.stop.cancelled()=>Ok(None),
                reply=step=>reply,
            }
        }
        .boxed()
    }
}

pub(super) fn encode(reply: RawReply) -> EncodedValue {
    EncodedValue {
        json: reply.json.get().as_bytes().to_vec(),
        attachments: reply.attachments,
    }
}

pub(super) fn failure(error: &ClientError) -> DispatchError {
    match error {
        ClientError::Canceled => DispatchError::Canceled,
        ClientError::Remote(_) | ClientError::Unavailable { .. } => {
            DispatchError::Remote(Box::new(wire_error(error)))
        }
        ClientError::Reply { .. }
        | ClientError::Request { .. }
        | ClientError::RunFolder(_)
        | ClientError::ScheduledService(_)
        | ClientError::Token { .. } => {
            DispatchError::Internal("The selected machine could not complete the request".into())
        }
    }
}
