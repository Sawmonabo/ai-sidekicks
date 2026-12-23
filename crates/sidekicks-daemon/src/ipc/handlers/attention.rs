//! The attention methods: `attention.subscribe`, the projection of what needs the person, live;
//! `attention.banner.settle`, what this machine's main did with a banner;
//! `attention.seen.update`, a session or workflow run marked seen; `attention.delivery.list`, what
//! each delivery channel holds and last did; and the delivery channels' methods.

use std::sync::Arc;

use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_session::attention::delivery::digest::EmailDigest;
use sidekicks_session::attention::delivery::web_address::sender::WebAddressSender;
use sidekicks_session::attention::service::AttentionService;

use crate::ipc::handlers::attention::banner_settle::register_banner_settle;
use crate::ipc::handlers::attention::delivery::register_delivery_methods;
use crate::ipc::handlers::attention::seen_update::register_seen_update;
use crate::ipc::handlers::attention::subscribe::register_attention_subscribe;
use crate::ipc::handlers::attention::web_address::register_web_address_methods;

mod banner_settle;
mod delivery;
mod mail_account;
mod mail_password;
mod seen_update;
mod subscribe;
mod web_address;

/// Registers the projection, seen mark and both senders. A duplicate method fails the start.
pub(crate) fn register_attention_methods(
    builder: &mut MethodRegistryBuilder,
    attention: Arc<AttentionService>,
    web_address: Arc<WebAddressSender>,
    digest: Arc<EmailDigest>,
) -> Result<(), RegistrationError> {
    register_attention_subscribe(builder, Arc::clone(&attention))?;
    register_banner_settle(builder, Arc::clone(&attention))?;
    register_seen_update(builder, attention)?;
    register_web_address_methods(builder, &web_address)?;
    mail_account::register_mail_account_methods(builder, &digest)?;
    mail_password::register_mail_password_methods(builder, &digest)?;
    register_delivery_methods(builder, web_address, digest)
}
