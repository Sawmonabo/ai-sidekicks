//! Cancellation while an event write is waiting to join the writer queue.

use std::fmt;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

/// Every append checks the token and any live authority at enqueue.
/// A batch also wakes on cancellation while waiting for its session locks.
#[derive(Clone)]
pub struct AppendCancellation {
    pub(super) token: CancellationToken,
    current: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl AppendCancellation {
    /// Keep a live check alongside the wakeup. It must be safe to call
    /// synchronously while the relevant session append locks are held.
    pub fn while_current(
        token: CancellationToken,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            token,
            current: Some(Arc::new(current)),
        }
    }

    /// Keep the same token and require a second live fact at the same enqueue boundary.
    /// Like the original check, this runs synchronously under the append locks.
    pub fn requiring(self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self::while_current(self.token, move || {
            self.current.as_ref().is_none_or(|current| current()) && check()
        })
    }

    /// Refuse a new write if canceled or if its live check no longer holds.
    pub fn is_canceled(&self) -> bool {
        self.token.is_cancelled() || self.current.as_ref().is_some_and(|current| !current())
    }
}

impl From<CancellationToken> for AppendCancellation {
    fn from(token: CancellationToken) -> Self {
        Self {
            token,
            current: None,
        }
    }
}

impl fmt::Debug for AppendCancellation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppendCancellation")
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}
