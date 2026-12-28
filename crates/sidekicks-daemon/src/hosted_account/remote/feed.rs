//! One retained device reading per approved connection lifetime. Local readers
//! share a watch and only copy its newest value when they have lane credit.

use std::future::ready;
use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::device::{
    DeviceListHeldReason, DeviceListReading, DeviceListSnapshot, DeviceListUnreadReason,
    MachineKeyReplacement,
};
use sidekicks_contracts::machine::id::MachineId;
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
pub(super) struct Reading {
    displaced: bool,
    state: State,
}

#[derive(Clone)]
enum State {
    Waiting,
    Unread(DeviceListUnreadReason),
    Read {
        list: Arc<DeviceListSnapshot>,
        key_replacements: Arc<Vec<MachineKeyReplacement>>,
        as_of: WireInstant,
        held: Option<DeviceListHeldReason>,
    },
}

impl Reading {
    fn unread(reason: DeviceListUnreadReason) -> Self {
        Self {
            displaced: false,
            state: State::Unread(reason),
        }
    }
}

impl RemoteGrant {
    /// The existing enabled registration's device reading. Session tools never
    /// initiate a control-plane read or revive a disabled or displaced listener.
    pub(crate) fn active_machines(&self) -> Option<Arc<DeviceListSnapshot>> {
        let values = lock(&self.list).upgrade()?;
        let reading = values.borrow();
        if reading.displaced || self.stop.is_cancelled() {
            return None;
        }
        match &reading.state {
            State::Read { list, .. } => {
                Self::enabled(list, &self.identity.machine_id).then(|| Arc::clone(list))
            }
            State::Waiting | State::Unread(_) => None,
        }
    }

    /// Whether this machine still accepts remote connections at this verified snapshot.
    pub(crate) fn enabled(list: &DeviceListSnapshot, id: &MachineId) -> bool {
        list.machines
            .iter()
            .any(|machine| &machine.machine_id == id && machine.remote_control)
    }

    /// The grant's key can remain trusted when the other computer turns access off.
    /// A transient outage retains the last verified snapshot and never infers removal.
    pub(crate) async fn until_disabled(&self, target: &MachineId) {
        let Some(mut readings) = lock(&self.list).upgrade().map(|values| values.subscribe()) else {
            return;
        };
        let _closed = readings
            .wait_for(|reading| {
                reading.displaced
                    || matches!(
                        &reading.state,
                        State::Read { list, .. } if !Self::enabled(list, target)
                    )
            })
            .await;
    }

    /// Whether this signed-in computer's connection is parked at the current key.
    pub(crate) fn displaced(&self) -> bool {
        !self.stop.is_cancelled()
            && lock(&self.list)
                .upgrade()
                .is_some_and(|values| values.borrow().displaced)
    }

    /// Update the same reading used for status and live changes without replacing the list.
    pub(crate) fn set_displaced(&self, displaced: bool) {
        if let Some(values) = lock(&self.list).upgrade() {
            values.send_if_modified(|reading| {
                std::mem::replace(&mut reading.displaced, displaced) != displaced
            });
        }
    }

    /// Open the local reading for one enabled lifetime, before the first registration.
    pub(crate) fn devices(&self, displaced: bool) -> DeviceFollower {
        let values = Arc::new(watch::Sender::new(Reading {
            displaced,
            state: State::Waiting,
        }));
        *lock(&self.list) = Arc::downgrade(&values);
        DeviceFollower {
            values,
            signed_out: self.stop.clone(),
        }
    }
}

impl DeviceFollower {
    /// Session sends reuse this lifetime and the signed peer reading. A lost
    /// connection pauses delivery, and a new reading prompts reconciliation.
    pub(crate) async fn follow_messages(
        &self,
        grant: &RemoteGrant,
        messages: &crate::orchestration::session_messages::SessionMessageService,
        transfers: Option<&crate::ipc::handlers::session::transfer::SessionTransfers>,
    ) {
        let mut readings = self.values.subscribe();
        let mut identities = grant.peers();
        let Some(peers) = messages.peers.get() else {
            return std::future::pending().await;
        };
        let following = messages.follow_outbox(grant);
        tokio::pin!(following);
        loop {
            tokio::select! {
                result = readings.changed() => if result.is_err() { return; },
                result = identities.changed() => if result.is_err() { return; },
                ()=&mut following=>return,
            }
            peers.outbox.send_replace(());
            if let Some(transfers) = transfers {
                transfers.wake();
            }
        }
    }

    /// Keep the last verified list through a failed connection attempt.
    pub(crate) fn unreachable(&self) {
        self.values
            .send_if_modified(|reading| match &mut reading.state {
                State::Read { held, .. } => {
                    held.replace(DeviceListHeldReason::Unreachable)
                        != Some(DeviceListHeldReason::Unreachable)
                }
                State::Waiting => {
                    reading.state = State::Unread(DeviceListUnreadReason::Unreachable);
                    true
                }
                State::Unread(_) => false,
            });
    }

    pub(super) fn connecting(&self) {
        self.values
            .send_if_modified(|reading| match &mut reading.state {
                State::Read { held, .. } if held.is_some() => {
                    held.replace(DeviceListHeldReason::Connecting)
                        != Some(DeviceListHeldReason::Connecting)
                }
                State::Read { .. } | State::Waiting | State::Unread(_) => false,
            });
    }

    pub(super) fn replace(
        &self,
        list: DeviceListSnapshot,
        key_replacements: Arc<Vec<MachineKeyReplacement>>,
    ) {
        self.values.send_modify(|reading| {
            reading.state = State::Read {
                list: Arc::new(list),
                key_replacements,
                as_of: WireInstant::now(),
                held: None,
            }
        });
    }
}

impl Drop for DeviceFollower {
    fn drop(&mut self) {
        // A slow reader may still be awaiting credit. Remove even its waiting
        // list before closing its feed.
        self.values.send_replace(if self.signed_out.is_cancelled() {
            Reading::unread(DeviceListUnreadReason::SignedOut)
        } else {
            Reading {
                displaced: false,
                state: State::Waiting,
            }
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
            Err(_) => watch::channel(Reading::unread(DeviceListUnreadReason::Unreachable)).1,
            Ok(None) => watch::channel(Reading::unread(DeviceListUnreadReason::SignedOut)).1,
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
                        Ok(Some((list, key_replacements))) => Reading {
                            displaced: false,
                            state: State::Read {
                                key_replacements,
                                list: Arc::new(list),
                                as_of: WireInstant::now(),
                                held: Some(DeviceListHeldReason::NotFollowing),
                            },
                        },
                        _ => Reading::unread(DeviceListUnreadReason::Unreachable),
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
            source.wait_for(|value| !matches!(value.state, State::Waiting)),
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
                    displaced: false,
                })));
            }
            let timeout = std::mem::take(&mut first);
            let displaced = reading.displaced;
            ready(Ok(match reading.state {
                State::Waiting if timeout => Some(DeviceListReading::Unread {
                    reason: DeviceListUnreadReason::Unreachable,
                    displaced,
                }),
                State::Waiting => None,
                State::Unread(reason) => Some(DeviceListReading::Unread { reason, displaced }),
                State::Read {
                    list,
                    key_replacements,
                    held: None,
                    ..
                } => Some(DeviceListReading::Live {
                    list: Arc::unwrap_or_clone(list),
                    key_replacements: Arc::unwrap_or_clone(key_replacements),
                    displaced,
                }),
                State::Read {
                    list,
                    key_replacements,
                    as_of,
                    held: Some(reason),
                } => Some(DeviceListReading::Held {
                    list: Arc::unwrap_or_clone(list),
                    key_replacements: Arc::unwrap_or_clone(key_replacements),
                    displaced,
                    as_of,
                    reason,
                }),
            }))
        }))
    }
}
