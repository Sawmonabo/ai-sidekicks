//! A live read belongs to the verified grant that opened it. Ending that grant
//! discards even undelivered frames and wakes an idle response by dropping its sender.

use std::convert::Infallible;
use std::pin::pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::response::sse::Event;
use axum::response::{IntoResponse, Response, Sse};
use futures::channel::mpsc;
use futures::future::{Either, select};
use futures::stream::{self, StreamExt};

use super::{DeviceUpdates, Presence};
use crate::account::token::issuer::AccessClaims;
use crate::rate_limit::limiter::Clock;
use crate::server::log_internal_failure;

/// The account writer holds the only strong reference to this stream's grant.
pub(super) struct Listener {
    /// The access token and family that can end this subscription.
    pub(super) grant: Arc<AccessClaims>,
    sender: mpsc::Sender<Arc<[Event]>>,
}

/// The live response. Dropping it removes just this registration from the user's index.
pub(super) struct Subscription {
    user: String,
    grant: Weak<AccessClaims>,
    updates: DeviceUpdates,
    clock: Clock,
    receiver: mpsc::Receiver<Arc<[Event]>>,
    batch: Arc<[Event]>,
    next: usize,
}

impl Listener {
    /// Keep at most one waiting commit behind the one being sent. A slow connection
    /// closes instead of missing changes or blocking the writer.
    pub(super) fn send(&mut self, batch: &Arc<[Event]>) -> bool {
        self.sender.try_send(Arc::clone(batch)).is_ok()
    }
}

impl Subscription {
    /// Join under the writer before reading the account rows.
    pub(super) fn join(
        updates: DeviceUpdates,
        claims: &AccessClaims,
        clock: Clock,
    ) -> (Self, Presence) {
        // futures mpsc reserves one slot per sender. This sole sender is never cloned.
        let (sender, receiver) = mpsc::channel(0);
        let active = Arc::new(claims.clone());
        let grant = Arc::downgrade(&active);
        let user = claims.user_id.clone();
        let presence = updates.with_account(&user, |account| {
            account.listeners.push(Listener {
                grant: active,
                sender,
            });
            let mut presence = account.connections.presence();
            presence.last_seen.clone_from(&account.last_seen);
            presence
        });
        (
            Self {
                user,
                grant,
                updates,
                clock,
                receiver,
                batch: Arc::default(),
                next: 0,
            },
            presence,
        )
    }

    /// Set the initial snapshot before handing the response to the host.
    pub(super) fn start(&mut self, snapshot: Event) {
        self.batch = Arc::from([snapshot]);
    }

    fn remaining(&self) -> Option<Duration> {
        let now = (self.clock)()
            .inspect_err(|error| log_internal_failure(None, error))
            .ok()?;
        let expires_at = self.grant.upgrade()?.expires_at;
        let remaining = Duration::try_from(expires_at.duration_since(now)).ok()?;
        (!remaining.is_zero()).then_some(remaining)
    }

    async fn next_event(&mut self) -> Option<Event> {
        const KEEP_ALIVE: Duration = Duration::from_secs(15);
        loop {
            let remaining = self.remaining()?;
            if let Some(event) = self.batch.get(self.next).cloned() {
                self.next += 1;
                if self.next == self.batch.len() {
                    self.batch = Arc::default();
                    self.next = 0;
                }
                return Some(event);
            }
            let wake = pin!(wait(KEEP_ALIVE.min(remaining)));
            match select(self.receiver.next(), wake).await {
                Either::Left((batch, _)) => self.batch = batch?,
                Either::Right(_) => {
                    self.remaining()?;
                    return Some(Event::default().comment("keepalive"));
                }
            }
        }
    }
}

impl IntoResponse for Subscription {
    fn into_response(self) -> Response {
        Sse::new(stream::unfold(self, |mut subscription| async move {
            let event = subscription.next_event().await?;
            Some((Ok::<_, Infallible>(event), subscription))
        }))
        .into_response()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.updates.with_account(&self.user, |account| {
            account
                .listeners
                .retain(|listener| !listener.sender.is_connected_to(&self.receiver));
        });
    }
}

/// Wait for an account event deadline on either host.
pub(in crate::account) async fn wait(duration: Duration) {
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep(duration).await;
    #[cfg(target_arch = "wasm32")]
    worker::send::SendFuture::new(worker::Delay::from(duration)).await;
}
