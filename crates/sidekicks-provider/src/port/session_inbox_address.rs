//! A session's inbox address in one place, answered by the driver of the provider whose sessions
//! must answer that inbox, so no code outside that driver names the provider's socket rules.

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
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

/// The session's bound inboxes and the distribution that owns it, if any.
#[derive(Default)]
pub struct BoundInboxes {
    /// The native socket or pipe, absent while a listener has yet to bind or has ended.
    pub native: Option<FilesystemPath>,
    /// The session's own distribution, even while that distribution is asleep.
    pub owner: Option<WslPlace>,
    /// Each listening distribution and the path it reported.
    pub distributions: Vec<(WslPlace, FilesystemPath)>,
}

/// The live inboxes a session can receive messages through.
pub trait SessionInboxAddresser: Send + Sync {
    /// Read the listener host's current addresses.
    fn bound_inboxes(&self, session_id: &SessionId) -> BoundInboxes;

    /// Subscribe before reading. Each item requests a fresh snapshot and dropping the stream
    /// releases its registration immediately.
    fn address_changes(&self, session_id: SessionId) -> BoxStream<'static, ()>;
}
