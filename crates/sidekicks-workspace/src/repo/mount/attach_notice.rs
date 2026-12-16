//! Notifies readers of the attached roots after a project is attached, detached or moved.

use tokio::sync::watch;

/// One notice per change of the attached roots. Multiple changes during a read take one more read.
#[derive(Debug)]
pub struct ProjectAttachNotice {
    raised: watch::Sender<()>,
}

impl Default for ProjectAttachNotice {
    fn default() -> Self {
        Self {
            raised: watch::Sender::new(()),
        }
    }
}

impl ProjectAttachNotice {
    /// Wakes each reader after the change commits.
    pub(crate) fn raise(&self) {
        self.raised.send_replace(());
    }

    /// Follows changes from now on. Subscribe before reading the current roots.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.raised.subscribe()
    }
}
