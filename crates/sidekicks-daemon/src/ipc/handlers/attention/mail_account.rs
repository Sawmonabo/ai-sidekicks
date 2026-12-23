//! The email digest's browser sign-in and sign-out.

use std::sync::Arc;

use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;

mod sign_in;
mod sign_out;

/// Registers both mail account methods. A duplicate registration fails the start.
pub(super) fn register_mail_account_methods(
    builder: &mut MethodRegistryBuilder,
    digest: &Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    sign_in::register_sign_in(builder, Arc::clone(digest))?;
    sign_out::register_sign_out(builder, Arc::clone(digest))
}
