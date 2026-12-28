//! Person-only management of incoming event grants. No session tool exposes these methods.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::controls::methods::{
    SessionAddressedRequest, SessionWebhookCreate, SessionWebhookCreateRequest, SessionWebhookList,
    SessionWebhookRevoke, SessionWebhookRevokeRequest,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};

use crate::orchestration::session_messages::SessionMessageService;
use crate::orchestration::session_messages::send::SessionSendError;

/// Register the inspector controls. Fails on duplicate registration.
pub(crate) fn register_session_webhooks(
    registry: &mut MethodRegistryBuilder,
    messages: Arc<SessionMessageService>,
) -> Result<(), RegistrationError> {
    let listing = Arc::clone(&messages);
    registry.register::<SessionWebhookList, _>(
        move |request: SessionAddressedRequest, _: HandlerContext| {
            let messages = Arc::clone(&listing);
            async move {
                messages
                    .list_webhooks(request.session_id)
                    .await
                    .map_err(refusal)
            }
            .boxed()
        },
    )?;
    let creating = Arc::clone(&messages);
    registry.register::<SessionWebhookCreate, _>(
        move |request: SessionWebhookCreateRequest, context: HandlerContext| {
            let messages = Arc::clone(&creating);
            async move {
                messages
                    .create_webhook(request, context.cancellation)
                    .await
                    .map_err(refusal)
            }
            .boxed()
        },
    )?;
    registry.register::<SessionWebhookRevoke, _>(
        move |request: SessionWebhookRevokeRequest, context: HandlerContext| {
            let messages = Arc::clone(&messages);
            async move {
                messages
                    .revoke_webhook(request, context.cancellation)
                    .await
                    .map_err(refusal)
            }
            .boxed()
        },
    )?;
    Ok(())
}

fn refusal(error: SessionSendError) -> HandlerError {
    match error {
        SessionSendError::Provider(error) => error.into(),
        SessionSendError::Denied => HandlerError::Canceled,
        SessionSendError::Refused(words) => {
            DomainError::new(words, RefusalCode::SessionChangeRefused).into()
        }
        other @ (SessionSendError::Directory(_)
        | SessionSendError::Staging(_)
        | SessionSendError::Driver(_)
        | SessionSendError::Messaging(_)
        | SessionSendError::Event(_)
        | SessionSendError::Draft(_)
        | SessionSendError::Query(_)
        | SessionSendError::Read(_)
        | SessionSendError::Internal(_)
        | SessionSendError::RequestRefresh(_)) => HandlerError::Internal(Box::new(other)),
    }
}
