//! Changes to the outgoing mail password, never returned by the service.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::attention::{
    AttentionMailPasswordDelete, AttentionMailPasswordUpdate, AttentionMailPasswordUpdateRequest,
    AttentionMailboxRequest,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;

/// Registers both writes. A duplicate method fails the start.
pub(super) fn register_mail_password_methods(
    builder: &mut MethodRegistryBuilder,
    digest: &Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    let save = Arc::clone(digest);
    builder.register::<AttentionMailPasswordUpdate, _>(
        move |request: AttentionMailPasswordUpdateRequest, _context: HandlerContext| {
            let digest = Arc::clone(&save);
            async move {
                digest
                    .save_password(&request.expected, request.password)
                    .await?;
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    let remove = Arc::clone(digest);
    builder.register::<AttentionMailPasswordDelete, _>(
        move |request: AttentionMailboxRequest, _context: HandlerContext| {
            let digest = Arc::clone(&remove);
            async move {
                digest.remove_password(&request.expected).await?;
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )
}
