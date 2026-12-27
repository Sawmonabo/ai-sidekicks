//! Connections join the same account writer as subscriptions. A close identifies an exact
//! socket, so a late disconnect cannot retire its replacement. The index holds no payloads.

use std::collections::HashMap;

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::forwarding::Route;
use sidekicks_contracts::trust_statement::TrustStatement;

use super::snapshot::Presence;
use super::{Change, DeviceUpdates};
use crate::account::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStoreError, SharedAccountStore};
use crate::rate_limit::limiter::Clock;
use crate::relay::{Admission, Connection, End, Outlet};
use crate::server::router::ControlPlaneRefusal;

/// The routing index for one account. A slot lasts at most as long as its socket.
#[derive(Default)]
pub(super) struct Connections(HashMap<Route, Slot>);

/// The broker's access to admission and lifetime. Contains no signing or decryption keys.
#[derive(Clone)]
pub(crate) struct Sockets<S> {
    store: S,
    devices: DeviceUpdates,
    clock: Clock,
    #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
    delegated_zone: bool,
}

struct Slot {
    socket: Connection,
    outlet: Outlet,
}

impl Change {
    fn revokes(&self, socket: &Connection) -> bool {
        let pair = &socket.pair;
        let machine = |id: &MachineId| {
            pair.machine_id == *id
                || matches!(&pair.peer, PeerId::Machine {machine_id} if machine_id == id)
        };
        match self {
            Self::Disabled(id) => machine(id),
            Self::Statement(statement) => match &**statement {
                TrustStatement::DeviceRevoked { device_id, .. } => {
                    matches!(&pair.peer, PeerId::Device {device_id: id} if id == device_id)
                }
                TrustStatement::MachineRemoved { machine_id, .. } => machine(machine_id),
                _ => false,
            },
            _ => self.ends(&socket.family, &socket.access),
        }
    }
}

impl Connections {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Compute the visible list only when a reader needs it. A device can have routes to
    /// several machines. Losing one of them does not disconnect that device.
    pub(super) fn presence(&self) -> Presence {
        let mut presence = Presence::default();
        for slot in self.0.values() {
            presence.include(&slot.socket);
        }
        presence
    }

    fn listener(&self, machine: &MachineId) -> Option<&Slot> {
        self.0.values().find(|slot| {
            let pair = &slot.socket.pair;
            &pair.machine_id == machine && pair.listener()
        })
    }

    /// Removing a listening socket also closes every peer it multiplexed.
    fn remove(&mut self, id: Route, end: End, dependents: End) -> Vec<Connection> {
        let Some(slot) = self.0.remove(&id) else {
            return Vec::new();
        };
        let pair = &slot.socket.pair;
        slot.outlet.close(&slot.socket, end);
        let mut removed = Vec::new();
        if pair.listener() {
            self.0.retain(|_, peer| {
                if peer.socket.pair.machine_id != pair.machine_id {
                    return true;
                }
                peer.outlet.close(&peer.socket, dependents);
                removed.push(peer.socket.clone());
                false
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !pair.listener()
            && let Some(machine) = self.listener(&pair.machine_id)
        {
            machine.outlet.announce(&slot.socket, false);
        }
        removed.push(slot.socket);
        removed
    }

    pub(super) fn revoke(&mut self, changes: &[Change]) -> Vec<Connection> {
        let ids: Vec<_> = self
            .0
            .iter()
            .filter_map(|(id, slot)| {
                changes
                    .iter()
                    .any(|change| change.revokes(&slot.socket))
                    .then_some(*id)
            })
            .collect();
        ids.into_iter()
            .flat_map(|id| self.remove(id, End::Revoked, End::Revoked))
            .collect()
    }

    fn open(&mut self, socket: &mut Connection, outlet: Outlet, now: i64) -> Vec<Connection> {
        let old = self.0.values().find(|slot| slot.socket.pair == socket.pair);
        let removed = if let Some(slot) = old {
            let id = slot.socket.route;
            let end = socket.replacing(&slot.socket, now);
            let dependents = end.for_dependents();
            #[cfg(target_arch = "wasm32")]
            let dependents = if socket.object != slot.socket.object {
                End::Moved
            } else {
                dependents
            };
            self.remove(id, end, dependents)
        } else {
            Vec::new()
        };
        #[cfg(not(target_arch = "wasm32"))]
        if !socket.pair.listener()
            && let Some(machine) = self.listener(&socket.pair.machine_id)
        {
            machine.outlet.announce(socket, true);
        }
        self.0.insert(
            socket.route,
            Slot {
                socket: socket.clone(),
                outlet,
            },
        );
        removed
    }
}

impl<S: SharedAccountStore, V, L> AccountRoutes<S, V, L> {
    /// Share the account writer and its live list, without sharing its keys.
    pub(crate) fn sockets(&self) -> Sockets<S> {
        Sockets {
            store: self.store.clone(),
            devices: self.devices.clone(),
            clock: self.clock,
            #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
            delegated_zone: self.delegated_zone,
        }
    }
}

impl<S: SharedAccountStore> Sockets<S> {
    /// Resolve the machine's signed DNS label and its one active socket under the
    /// same account writer. Revocation or replacement ends this exact outlet.
    #[cfg(all(feature = "self-host", not(target_arch = "wasm32")))]
    pub(crate) async fn port_listener(
        &self,
        label: String,
    ) -> Result<Option<Outlet>, AccountStoreError> {
        if !self.delegated_zone {
            return Ok(None);
        }
        let devices = self.devices.clone();
        self.store
            .run_step(move |store| {
                let Some((user, machine)) =
                    crate::account::challenge::enabled_machine(store, &label)?
                else {
                    return Ok(None);
                };
                Ok(devices.with_account(&user, |account| {
                    account
                        .connections
                        .listener(&machine)
                        .map(|slot| slot.outlet.clone())
                }))
            })
            .await
    }

    /// Return the exact current outlet only while this socket remains active.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn destination(&self, socket: &Connection, target: Option<Route>) -> Option<Outlet> {
        self.devices.with_account(&socket.user, |account| {
            let active = &account.connections;
            let source = active.0.get(&socket.route)?;
            let machine = &source.socket.pair.machine_id;
            let slot = match target {
                None => active.listener(machine)?,
                Some(route) => {
                    let other = active.0.get(&route)?;
                    if other.socket.pair.machine_id != *machine || other.socket.pair.listener() {
                        return None;
                    }
                    other
                }
            };
            Some(slot.outlet.clone())
        })
    }

    /// A socket that was authorized before the upgrade may have lost its grant while the
    /// upgrade was pending. Check in the writer before publishing, displacing or moving.
    pub(crate) async fn connect(
        &self,
        admission: Admission,
        outlet: Outlet,
    ) -> Result<Connection, ControlPlaneRefusal> {
        let clock = self.clock;
        let devices = self.devices.clone();
        let updates = self.devices.clone();
        let result = self
            .store
            .run_step_then(
                move |store| -> RouteOutcome<_> {
                    let now = clock()?;
                    if let Err(error) = admission.authorized(store, now)? {
                        return Ok(Err(error));
                    }
                    let claims = admission.caller.claims;
                    let pair = admission.pair;
                    if !pair.listener()
                        && !devices.with_account(&claims.user_id, |account| {
                            let listening = account.connections.listener(&pair.machine_id);
                            #[cfg(target_arch = "wasm32")]
                            let listening =
                                listening.filter(|slot| slot.socket.route == outlet.listener);
                            listening.is_some()
                        })
                    {
                        return Ok(Err(ControlPlaneRefusal::MachineUnreachable));
                    }
                    #[cfg(target_arch = "wasm32")]
                    if !outlet.claim(store, &pair, &claims.user_id)? {
                        return Ok(Err(ControlPlaneRefusal::MachineUnreachable));
                    }
                    let socket = Connection {
                        #[cfg(not(target_arch = "wasm32"))]
                        route: sidekicks_contracts::relay::forwarding::Envelope::open(
                            pair.peer.clone(),
                        )
                        .route,
                        #[cfg(target_arch = "wasm32")]
                        route: outlet.route,
                        #[cfg(target_arch = "wasm32")]
                        jkt: claims.jkt,
                        pair,
                        user: claims.user_id,
                        family: claims.family_id,
                        access: claims.jti,
                        displaced: Vec::new(),
                        #[cfg(target_arch = "wasm32")]
                        object: outlet.name.clone(),
                        #[cfg(target_arch = "wasm32")]
                        listener: outlet.listener,
                    };
                    Ok(Ok((socket, now.as_millisecond(), outlet)))
                },
                move |store, outcome| {
                    outcome.map(|(mut socket, now, outlet)| {
                        let user = socket.user.clone();
                        let ended = updates.with_account(&user, |account| {
                            account.connections.open(&mut socket, outlet, now)
                        });
                        updates.publish(store, &user, vec![Change::Refresh], ended, clock);
                        socket
                    })
                },
            )
            .await;
        settle(None, result)
    }

    /// Every host reports the same final close, including error exits.
    pub(crate) async fn disconnected(
        &self,
        user: String,
        routes: impl IntoIterator<Item = Route> + Send + 'static,
    ) -> Result<(), AccountStoreError> {
        let updates = self.devices.clone();
        let clock = self.clock;
        self.store
            .run_step_then(
                |_| Ok(()),
                move |store, ()| {
                    let ended: Vec<_> = updates.with_account(&user, |account| {
                        routes
                            .into_iter()
                            .flat_map(|route| {
                                account.connections.remove(route, End::Closed, End::Closed)
                            })
                            .collect()
                    });
                    if !ended.is_empty() {
                        updates.publish(store, &user, vec![Change::Refresh], ended, clock);
                    }
                },
            )
            .await
    }
}

#[cfg(target_arch = "wasm32")]
impl<S: SharedAccountStore> Sockets<S> {
    /// A visitor may only reach an object created by a live listening machine.
    pub(crate) fn listener(&self, user: &str, machine: &MachineId) -> Option<Route> {
        self.devices.with_account(user, |account| {
            account
                .connections
                .listener(machine)
                .map(|slot| slot.socket.route)
        })
    }

    /// Only attachments from actually open sockets restore a slot. Never replay an
    /// announcement or count restoring the same connection as another displacement.
    pub(crate) async fn restore(
        &self,
        live: Vec<Connection>,
        retired: crate::relay::worker::Retirements,
    ) -> Result<(), AccountStoreError> {
        let devices = self.devices.clone();
        self.store
            .run_step_then(
                move |store| {
                    let mut slots = Vec::new();
                    for socket in live {
                        let accepted = socket.still_bound(store)?
                            && socket.pair.permission(store, &socket.user)?.is_ok();
                        let outlet =
                            retired.outlet(socket.object.clone(), socket.route, socket.listener);
                        slots.push((Slot { socket, outlet }, accepted));
                    }
                    slots.sort_unstable_by_key(|(slot, _)| !slot.socket.pair.listener());
                    Ok(slots)
                },
                move |_, slots| {
                    for (slot, accepted) in slots {
                        let user = slot.socket.user.clone();
                        devices.with_account(&user, |account| {
                            let active = &mut account.connections;
                            let pair = &slot.socket.pair;
                            if !accepted
                                || !pair.listener()
                                    && active.listener(&pair.machine_id).is_none_or(|machine| {
                                        machine.socket.route != slot.socket.listener
                                    })
                            {
                                slot.outlet.close(&slot.socket, End::Revoked);
                            } else {
                                active.0.insert(slot.socket.route, slot);
                            }
                        });
                    }
                },
            )
            .await
    }

    /// A real read may follow a missed close, or forty-five seconds of silence while
    /// an object slept. Confirm just this user's routes before publishing a new snapshot.
    pub(crate) async fn refresh(&self, env: &worker::Env, user: &str) -> worker::Result<()> {
        let current = self.devices.with_account(user, |account| {
            let mut objects = std::collections::BTreeMap::new();
            for slot in account.connections.0.values() {
                objects
                    .entry(slot.socket.object.clone())
                    .or_insert_with(Vec::new)
                    .push(slot.socket.route);
            }
            objects
        });
        // One publication for a read, even if it found several stale routes. A late
        // close can only remove a route present before the read began.
        let mut ended = Vec::new();
        for (object, routes) in current {
            let live = crate::relay::worker::live(env, &object).await?.routes();
            ended.extend(routes.into_iter().filter(|route| !live.contains(route)));
        }
        if !ended.is_empty() {
            self.disconnected(user.to_owned(), ended)
                .await
                .map_err(|error| worker::Error::RustError(error.to_string()))?;
        }
        Ok(())
    }
}
