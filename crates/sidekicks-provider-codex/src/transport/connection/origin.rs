//! Only the original socket registration can authorize a hook. Its lifetime
//! also bounds any additional dial that relies on its peer.

use tokio_util::sync::CancellationToken;

use super::CodexAppServerConnection;
use crate::transport::socket::CodexDial;

impl CodexAppServerConnection {
    /// How a second connection proves its peer and when that proof expires.
    /// A closed connection can no longer vouch for another dial.
    pub(crate) fn additional_dial(&self) -> Option<(CodexDial, CancellationToken)> {
        (!self.is_closed()).then(|| (self.peer.clone(), self.disconnected()))
    }
}
