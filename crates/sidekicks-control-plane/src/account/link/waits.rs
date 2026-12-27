//! An account update wakes only requests that are waiting on that pairing. The
//! waiter registers before reading and always reads the durable state again.

use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::channel::mpsc::{self, Receiver, Sender};
use futures::{StreamExt, future::select};
use jiff::Timestamp;
use sidekicks_contracts::device::PairingId;

use crate::account::devices;

type Wake = (PairingId, Sender<()>);

/// Only live HTTP requests have a listener. No pairing state is stored here.
#[derive(Default, Clone)]
pub(in crate::account) struct Waits(Arc<Mutex<Vec<Wake>>>);

pub(super) struct Listener {
    waits: Waits,
    receiver: Receiver<()>,
}

impl Waits {
    pub(super) fn listen(&self, id: &PairingId) -> Listener {
        let (sender, receiver) = mpsc::channel(1);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id.clone(), sender));
        Listener {
            waits: self.clone(),
            receiver,
        }
    }

    pub(super) fn changed(&self, id: &PairingId) {
        let mut listeners = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for (key, sender) in listeners.iter_mut() {
            if key == id {
                // A full channel already has its wake. A dropped request no longer needs one.
                let _sent = sender.try_send(());
            }
        }
    }
}

impl Listener {
    pub(super) async fn wait(mut self, expires_at: Timestamp, now: Timestamp) {
        let remaining = Duration::try_from(expires_at.duration_since(now)).unwrap_or_default();
        let timeout = pin!(devices::wait(remaining.min(Duration::from_secs(7))));
        select(self.receiver.next(), timeout).await;
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.waits
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, sender)| !sender.is_connected_to(&self.receiver));
    }
}
