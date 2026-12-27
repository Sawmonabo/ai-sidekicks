//! Every linked device can change the shared list. Individual connections belong to the
//! authenticated device that opened them.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::preview::port::{
    PreviewPortRefusalDetails, PreviewPortRequest, PreviewPortShareAdd,
    PreviewPortShareAddResponse, PreviewPortShareListFrame, PreviewPortShareRemove,
    PreviewPortShareRemoveResponse, PreviewPortShareSubscribe,
};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::Port;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::LatestValueFeed;
use sidekicks_store::database::writer::WriteError;

use crate::remote::shared_ports::loopback::SharedPortConnectError;
use crate::remote::shared_ports::{SharedPortAddError, SharedPorts};

/// Registers shared-port management and the tunnel methods. Re-sharing a port fails with
/// `preview.portShare.alreadyExists`; a table that cannot be written fails the call with nothing
/// changed. Fails the start when a method is already registered.
pub(crate) fn register_shared_port_methods(
    registry: &mut MethodRegistryBuilder,
    shared_ports: Arc<SharedPorts>,
) -> Result<(), RegistrationError> {
    super::tunnel::register(registry, &shared_ports)?;
    let adding = Arc::clone(&shared_ports);
    registry.register::<PreviewPortShareAdd, _>(
        move |request: PreviewPortRequest, _context: HandlerContext| {
            let shared_ports = Arc::clone(&adding);
            async move {
                let added_at = shared_ports.add(request.port).await.map_err(add_failure)?;
                Ok(PreviewPortShareAddResponse {
                    port: request.port,
                    added_at,
                })
            }
            .boxed()
        },
    )?;

    let removing = Arc::clone(&shared_ports);
    registry.register::<PreviewPortShareRemove, _>(
        move |request: PreviewPortRequest, _context: HandlerContext| {
            let shared_ports = Arc::clone(&removing);
            async move {
                shared_ports
                    .remove(request.port)
                    .await
                    .map_err(write_failure)?;
                Ok(PreviewPortShareRemoveResponse {
                    port: request.port,
                    removed: True::default(),
                })
            }
            .boxed()
        },
    )?;

    let following = shared_ports;
    registry.register_subscription::<PreviewPortShareSubscribe, _>(
        move |_params, _context: HandlerContext, subscription_id: SubscriptionId| {
            let shared_ports = Arc::clone(&following);
            async move {
                // The registry writes the acknowledgment before the feed's first read, so the
                // first list never reaches a client ahead of its subscription's id.
                let feed =
                    LatestValueFeed::open(|outlet| async move { Ok(shared_ports.follow(outlet)) })
                        .await?;
                let feed: Box<dyn Feed<Emission = PreviewPortShareListFrame>> = Box::new(feed);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )
}

/// The refusal of a forward or a web address asked for `port`, which is not shared.
pub(crate) fn port_not_shared(port: Port) -> DomainError {
    DomainError::new(
        SharedPortConnectError::NotShared { port }.to_string(),
        RefusalCode::PreviewPortNotShared,
    )
    .with_detail(PreviewPortRefusalDetails { port })
}

fn add_failure(error: SharedPortAddError) -> HandlerError {
    match error {
        SharedPortAddError::AlreadyShared { port } => DomainError::new(
            error.to_string(),
            RefusalCode::PreviewPortShareAlreadyExists,
        )
        .with_detail(PreviewPortRefusalDetails { port })
        .into(),
        SharedPortAddError::Write(error) => write_failure(error),
    }
}

// A table the daemon cannot write is a fault in the daemon.
fn write_failure(error: WriteError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}
