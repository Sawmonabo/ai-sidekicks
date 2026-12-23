//! Cancel a sign-in in progress and forget the signed-in account.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::attention::AttentionMailAccountSignOut;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;

/// Registers the sign-out that waits for any send to end before removing the token.
pub(super) fn register_sign_out(
    builder: &mut MethodRegistryBuilder,
    digest: Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    builder.register::<AttentionMailAccountSignOut, _>(move |_: EmptyPayload, _: HandlerContext| {
        let digest = Arc::clone(&digest);
        async move {
            digest.sign_out().await?;
            Ok(EmptyPayload {})
        }
        .boxed()
    })
}
