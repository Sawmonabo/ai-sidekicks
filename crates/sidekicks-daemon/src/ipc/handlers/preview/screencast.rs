//! Only a live authenticated channel can own a stream. The sign-in opener is also
//! available locally, where the native window itself owns the interaction.

use std::sync::Arc;

use futures::{FutureExt as _, future::BoxFuture};
use sidekicks_browser::host::Browser;
use sidekicks_browser::pages::Refusal;
use sidekicks_browser::screencast::{Subscription, Viewer};
use sidekicks_contracts::browser::BrowserSiteSignIn;
use sidekicks_contracts::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::preview::methods::{
    PreviewScreencastAcknowledge, PreviewScreencastEdit, PreviewScreencastInputSend,
    PreviewScreencastSubscribe, PreviewSignInPageClose,
};
use sidekicks_contracts::preview::screencast::PreviewScreencastElement;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};

use super::failure;
use crate::ipc::local_gateway::page_host::PageHostRole;

struct Pictures(Subscription);

impl Feed for Pictures {
    type Emission = PreviewScreencastElement;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<Self::Emission>, HandlerError>> {
        async move {
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            self.0.next().await.map_err(failure)
        }
        .boxed()
    }
}

fn sender(context: &HandlerContext) -> Option<Viewer> {
    let (peer, channel_key) = context.origin.remote_peer()?;
    Some(Viewer {
        peer,
        channel_key,
        transport: context.transport_id.0,
    })
}

pub(super) fn viewer(context: &HandlerContext) -> Result<Viewer, HandlerError> {
    sender(context).ok_or_else(|| failure(Refusal::NoPage.into()))
}

pub(super) fn register(
    registry: &mut MethodRegistryBuilder,
    browser: &Arc<Browser<PageHostRole>>,
) -> Result<(), RegistrationError> {
    let service = Arc::clone(browser);
    registry.register_subscription::<PreviewScreencastSubscribe, _>(
        move |request, context, subscription_id| {
            let browser = Arc::clone(&service);
            async move {
                let feed = browser
                    .screencast(viewer(&context)?, request, &context.cancellation)
                    .await
                    .map_err(failure)?
                    .ok_or(HandlerError::Canceled)?;
                let feed: Box<dyn Feed<Emission = PreviewScreencastElement>> =
                    Box::new(Pictures(feed));
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastAcknowledge, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .acknowledge(&viewer(&context)?, request)
                .await
                .map_err(failure)?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastInputSend, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .send_input(&viewer(&context)?, request, context.cancellation)
                .await
                .map_err(failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewScreencastEdit, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .edit(&viewer(&context)?, request, context.cancellation)
                .await
                .map_err(failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<BrowserSiteSignIn, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .sign_in(request, sender(&context), context.cancellation)
                .await
                .map_err(failure)
        }
        .boxed()
    })?;
    let service = Arc::clone(browser);
    registry.register::<PreviewSignInPageClose, _>(move |request, context| {
        let browser = Arc::clone(&service);
        async move {
            browser
                .close_sign_in(sender(&context).as_ref(), &request.page_id)
                .await
                .map_err(failure)
        }
        .boxed()
    })?;
    Ok(())
}
