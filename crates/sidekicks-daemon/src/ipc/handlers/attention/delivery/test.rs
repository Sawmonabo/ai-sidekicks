//! Send a test without touching scheduled attempts.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::attention::{
    AttentionDeliveryChannel, AttentionDeliveryTest, AttentionDeliveryTestRequest,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;

/// A duplicate registration fails the start.
pub(super) fn register_delivery_test(
    builder: &mut MethodRegistryBuilder,
    sender: Arc<WebAddressSender>,
    digest: Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    builder.register::<AttentionDeliveryTest, _>(
        move |request: AttentionDeliveryTestRequest, _context: HandlerContext| {
            let sender = Arc::clone(&sender);
            let digest = Arc::clone(&digest);
            async move {
                Ok(match request.channel {
                    AttentionDeliveryChannel::WebAddress => sender.test_web_address().await?,
                    AttentionDeliveryChannel::EmailDigest => digest.test_email().await?,
                })
            }
            .boxed()
        },
    )
}
