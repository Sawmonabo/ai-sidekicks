//! A session's inbox address in one place, answered by the driver of the provider whose sessions
//! must answer that inbox, so no code outside that driver names the provider's socket rules.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::id::SessionId;

use crate::driver::contract::error::DriverError;

/// A driver can host its own socket protocol for all sessions. Other drivers take messages
/// directly through their delivery operations.
pub trait SessionInboxProvider {
    /// Addresses can be read before the daemon registers its driver ports.
    fn session_inbox_addresser(&self) -> Option<Arc<dyn SessionInboxAddresser>> {
        None
    }

    /// Open the listener host after registration. Fails if the driver cannot initialize it.
    fn session_inbox_host(&self) -> Result<Option<Arc<dyn SessionInboxHost>>, DriverError> {
        Ok(None)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl SessionInboxProvider for crate::driver::contract::MockProviderDriver {}

/// Owns the listeners behind the published addresses across sleep and provider changes.
pub trait SessionInboxHost: Send + Sync {
    /// Listen for one hosted session on the computer and in the applicable distributions.
    fn listen(
        self: Arc<Self>,
        session_id: SessionId,
        place: Option<WslPlace>,
    ) -> BoxFuture<'static, ()>;

    /// Drop a closed session's listeners in all places.
    fn release(&self, session_id: SessionId);
}

/// The inbox addresses the daemon holds, per place, in each place's own form, so the provider's
/// sessions there answer a message sent from them.
pub trait SessionInboxAddresser: Send + Sync {
    /// The live native address, absent while a listener has yet to bind or has ended.
    fn native_inbox(&self, session_id: &SessionId) -> Option<FilesystemPath>;

    /// Live guest addresses read together with their distribution so a disappearing listener
    /// cannot be replaced by a guessed path.
    fn distribution_inboxes(&self, session_id: &SessionId) -> Vec<(WslPlace, FilesystemPath)>;
}
