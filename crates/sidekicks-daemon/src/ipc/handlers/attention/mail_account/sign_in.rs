//! The sign-in page the desktop opens in the default browser.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::attention::AttentionMailAccountSignIn;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;

/// Registers the sign-in that ends any earlier attempt.
pub(super) fn register_sign_in(
    builder: &mut MethodRegistryBuilder,
    digest: Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    builder.register::<AttentionMailAccountSignIn, _>(move |_: EmptyPayload, _: HandlerContext| {
        let digest = Arc::clone(&digest);
        async move { Ok(digest.sign_in().await?) }.boxed()
    })
}
