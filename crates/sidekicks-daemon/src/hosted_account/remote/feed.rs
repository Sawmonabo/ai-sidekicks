//! One retained device reading per approved connection lifetime. Local readers
//! share a watch and only copy its newest value when they have lane credit.

use std::future::ready;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::device::{
    DeviceListHeldReason, DeviceListReading, DeviceListSnapshot, DeviceListUnreadReason,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::{CallOrigin, HandlerError};
use sidekicks_ipc::stream::feed::Feed;
use sidekicks_ipc::stream::latest_value::watch_changes;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::{HostedSignIn, RemoteGrant};
use crate::hosted_account::oauth_client::CALL_TIMEOUT;

/// A grant never owns the list. Only the approved connection scope keeps it alive.
pub(super) type DeviceList = Arc<Mutex<Weak<watch::Sender<Reading>>>>;

/// The reader shared by a machine's connection attempts and its local subscribers.
pub(crate) struct DeviceFollower {
    values: Arc<watch::Sender<Reading>>,
    signed_out: CancellationToken,
}

#[derive(Clone)]
pub(super) enum Reading {
    Waiting,
    Unread(DeviceListUnreadReason),
    Read {
        list: Arc<DeviceListSnapshot>,
        as_of: WireInstant,
        held: Option<DeviceListHeldReason>,
    },
}

impl RemoteGrant {
    /// Open the local reading for one enabled lifetime, before the first registration.
    pub(crate) fn devices(&self) -> DeviceFollower {
        let values = Arc::new(watch::Sender::new(Reading::Waiting));
        *lock(&self.list) = Arc::downgrade(&values);
        DeviceFollower {
            values,
            signed_out: self.stop.clone(),
        }
    }
}

impl DeviceFollower {
    /// Keep the last verified list through a failed connection attempt.
    pub(crate) fn unreachable(&self) {
        self.values.send_if_modified(|reading| match reading {
            Reading::Read { held, .. } => {
                held.replace(DeviceListHeldReason::Unreachable)
                    != Some(DeviceListHeldReason::Unreachable)
            }
            Reading::Waiting => {
                *reading = Reading::Unread(DeviceListUnreadReason::Unreachable);
                true
            }
            Reading::Unread(_) => false,
        });
    }

    pub(super) fn connecting(&self) {
        self.values.send_if_modified(|reading| match reading {
            Reading::Read { held, .. } if held.is_some() => {
                held.replace(DeviceListHeldReason::Connecting)
                    != Some(DeviceListHeldReason::Connecting)
            }
            Reading::Read { .. } | Reading::Waiting | Reading::Unread(_) => false,
        });
    }

    pub(super) fn replace(&self, list: DeviceListSnapshot) {
        self.values.send_replace(Reading::Read {
            list: Arc::new(list),
            as_of: WireInstant::now(),
            held: None,
        });
    }
}

impl Drop for DeviceFollower {
    fn drop(&mut self) {
        // A slow reader may still be awaiting credit. Remove even its waiting
        // list before closing its feed.
        self.values.send_replace(if self.signed_out.is_cancelled() {
            Reading::Unread(DeviceListUnreadReason::SignedOut)
        } else {
            Reading::Waiting
        });
    }
}

impl HostedSignIn {
    /// Only this computer's authenticated local callers can follow this machine's
    /// list. Without a follower, one explicit read ends at its first snapshot.
    pub(crate) async fn subscribe_devices(
        self: &Arc<Self>,
        origin: &CallOrigin,
    ) -> Result<Box<dyn Feed<Emission = DeviceListReading>>, HandlerError> {
        self.require_local(origin)?;
        let deadline = Instant::now() + CALL_TIMEOUT;
        let mut signed_out = None;
        let mut source = match timeout_at(deadline, self.remote_grant()).await {
            Err(_) => watch::channel(Reading::Unread(DeviceListUnreadReason::Unreachable)).1,
            Ok(None) => watch::channel(Reading::Unread(DeviceListUnreadReason::SignedOut)).1,
            Ok(Some(grant)) => {
                signed_out = Some(grant.stop.clone());
                let follow = || {
                    lock(&grant.list)
                        .upgrade()
                        .map(|current| current.subscribe())
                };
                if let Some(current) = follow() {
                    current
                } else {
                    let single = match timeout_at(deadline, self.read_once(&grant)).await {
                        Ok(Some(list)) => Reading::Read {
                            list: Arc::new(list),
                            as_of: WireInstant::now(),
                            held: Some(DeviceListHeldReason::NotFollowing),
                        },
                        _ => Reading::Unread(DeviceListUnreadReason::Unreachable),
                    };
                    // If a local approval joined meanwhile, use that same grant's
                    // live reading instead. Otherwise the one-shot sender is gone.
                    follow().unwrap_or_else(|| watch::channel(single).1)
                }
            }
        };
        // The initial dial includes registration. An already held value is immediate.
        let timed_out = timeout_at(
            deadline,
            source.wait_for(|value| !matches!(value, Reading::Waiting)),
        )
        .await
        .is_err();
        source.mark_changed();
        let mut first = timed_out;
        Ok(watch_changes(source, move |reading| {
            if signed_out
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return ready(Ok(Some(DeviceListReading::Unread {
                    reason: DeviceListUnreadReason::SignedOut,
                })));
            }
            let timeout = std::mem::take(&mut first);
            ready(Ok(match reading {
                Reading::Waiting if timeout => Some(DeviceListReading::Unread {
                    reason: DeviceListUnreadReason::Unreachable,
                }),
                Reading::Waiting => None,
                Reading::Unread(reason) => Some(DeviceListReading::Unread { reason }),
                Reading::Read {
                    list, held: None, ..
                } => Some(DeviceListReading::Live {
                    list: Arc::unwrap_or_clone(list),
                }),
                Reading::Read {
                    list,
                    as_of,
                    held: Some(reason),
                } => Some(DeviceListReading::Held {
                    list: Arc::unwrap_or_clone(list),
                    as_of,
                    reason,
                }),
            }))
        }))
    }
}
