//! Read delivery status and send test messages on either channel.

use std::sync::Arc;

use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;

use crate::ipc::handlers::attention::delivery::list::register_delivery_list;

mod list;
mod test;

/// Registers status and test methods for both channels. A duplicate method fails the start.
pub(super) fn register_delivery_methods(
    builder: &mut MethodRegistryBuilder,
    web_address: Arc<WebAddressSender>,
    digest: Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    register_delivery_list(builder, Arc::clone(&web_address), Arc::clone(&digest))?;
    test::register_delivery_test(builder, web_address, digest)
}
