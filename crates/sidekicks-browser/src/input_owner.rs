//! The page lock admits one tool at a time. A download started during its inputs
//! keeps its own reply channel, even after the lock passes to a later action.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use sidekicks_contracts::preview::screencast::PreviewInputMessageId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

/// The receipt for one admitted transfer. Dropping it also ends a canceled transfer.
pub(crate) type Receipt = oneshot::Sender<PathBuf>;

/// The original browser call, until its last read or an early return.
pub(crate) struct Action<'a>(&'a Owner);

#[derive(Default)]
struct Inputs {
    sent: HashSet<PreviewInputMessageId>,
    started: Vec<oneshot::Receiver<PathBuf>>,
}

/// Kept by one live target. Child frames share this same page owner.
#[derive(Default)]
pub(crate) struct Owner {
    /// No session for a temporary login or site-data page.
    pub(crate) session: OnceLock<SessionId>,
    /// Paused or writing items reported by the native debugger's host.
    pub(crate) desktop: crate::saves::Desktop,
    active: Mutex<Option<Inputs>>,
}

impl Owner {
    /// Begin collecting input ids only after the caller and document have been checked.
    pub(crate) fn begin(&self) -> Action<'_> {
        *lock(&self.active) = Some(Inputs::default());
        Action(self)
    }

    /// An input reached the actual debugger dispatch boundary.
    pub(crate) fn sent(&self, id: PreviewInputMessageId) {
        if let Some(inputs) = lock(&self.active).as_mut() {
            inputs.sent.insert(id);
        }
    }

    /// A later local press supersedes the relayed inputs, never already started transfers.
    pub(crate) fn local(&self) {
        if let Some(active) = lock(&self.active).as_mut() {
            active.sent.clear();
        }
    }

    /// The pipe receives the page's own events in order. Main additionally identifies
    /// the last relayed input, which may predate this call.
    pub(crate) fn started(&self, message: Option<&PreviewInputMessageId>) -> Option<Receipt> {
        let mut active = lock(&self.active);
        let inputs = active.as_mut()?;
        if inputs.sent.is_empty() || inputs.started.len() == 64 {
            return None;
        }
        if message.is_some_and(|id| !inputs.sent.contains(id)) {
            return None;
        }
        let (send, receive) = oneshot::channel();
        inputs.started.push(receive);
        Some(send)
    }
}

impl Action<'_> {
    /// Stop accepting new starts before releasing the page lock. The outer tool
    /// deadline bounds the remaining transfers without holding up another caller.
    pub(crate) fn pending(self) -> Vec<oneshot::Receiver<PathBuf>> {
        lock(&self.0.active)
            .take()
            .map(|inputs| inputs.started)
            .unwrap_or_default()
    }
}

impl Drop for Action<'_> {
    fn drop(&mut self) {
        lock(&self.0.active).take();
    }
}
