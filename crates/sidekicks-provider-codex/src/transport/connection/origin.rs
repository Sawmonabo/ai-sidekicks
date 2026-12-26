//! Only the original socket registration can authorize a hook. Its lifetime
//! also bounds any additional dial that relies on its peer.

use sidekicks_contracts::place::WslPlace;
use sidekicks_ipc::caller_process::provider_services::ProviderHookOrigin;
use tokio_util::sync::CancellationToken;

use super::CodexAppServerConnection;
use crate::transport::socket::CodexDial;

impl CodexAppServerConnection {
    /// How a second connection proves its peer and when that proof expires.
    /// A closed connection can no longer vouch for another dial.
    pub(crate) fn additional_dial(&self) -> Option<(CodexDial, CancellationToken)> {
        (!self.is_closed()).then(|| (self.peer.clone(), self.disconnected()))
    }

    /// A matching open dial's cancellation, which ends a hook when the dial is retired.
    pub(crate) fn hook_access(
        &self,
        origin: &ProviderHookOrigin,
        place: Option<&WslPlace>,
    ) -> Option<CancellationToken> {
        let CodexDial::Additional(id) = &self.peer else {
            return None;
        };
        (origin.contains(place, *id) && !self.is_closed()).then(|| self.disconnected())
    }

    /// Stops delivery immediately, before a detached close can wait on the writer.
    pub(crate) fn revoke_hooks(&self) {
        self.shared.retired.cancel();
    }
}
