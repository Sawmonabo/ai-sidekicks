//! `attention.delivery.list`: what each delivery channel holds and last did.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::attention::{
    AttentionDeliveryList, AttentionDeliveryListResponse, AttentionMailboxRequest,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;

/// Registers `attention.delivery.list`, read from the keychain's accounts and the outcome rows.
pub(super) fn register_delivery_list(
    builder: &mut MethodRegistryBuilder,
    sender: Arc<WebAddressSender>,
    digest: Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    builder.register::<AttentionDeliveryList, _>(
        move |request: AttentionMailboxRequest, _context: HandlerContext| {
            let sender = Arc::clone(&sender);
            let digest = Arc::clone(&digest);
            async move {
                Ok(AttentionDeliveryListResponse {
                    web_address: sender.delivery().await?,
                    email_digest: digest.delivery(&request.expected).await?,
                })
            }
            .boxed()
        },
    )
}
