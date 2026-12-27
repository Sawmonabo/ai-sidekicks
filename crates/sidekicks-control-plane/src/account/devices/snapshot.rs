//! The signed list combines registration metadata with the statements already verified
//! on append. Only a live relay connection can establish presence.

use std::collections::{BTreeMap, BTreeSet};

use jiff::Timestamp;
use sidekicks_contracts::account::methods::{ExportedDevice, ExportedMachine};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::device::{DeviceEntry, DeviceListSnapshot, MachineEntry, PasskeyEntry};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::trust_statement::{
    DeviceId, IdentityPublicKey, MachineIdentityKey, TrustSigner, TrustStatement,
    TrustStatementHash, TrustStatementSignature,
};
use sidekicks_contracts::wire::instant::WireInstant;

use crate::account::records::{read_devices, read_machines};
use crate::account::user_record::read_user;
use crate::account_store::{AccountStore, AccountStoreError, SqlValue, map_chain};
use crate::rate_limit::limiter::Clock;
use crate::relay::Connection;
use crate::server::log_internal_failure;

/// The active connections and repeated displacements belonging to one account.
#[derive(Clone, Default)]
pub(super) struct Presence {
    machines: BTreeSet<MachineId>,
    devices: BTreeSet<DeviceId>,
    displaced: BTreeSet<DeviceId>,
    /// The last device close observed on this live read, including throttled writes.
    pub(super) last_seen: BTreeMap<DeviceId, Timestamp>,
}

struct Link {
    key: IdentityPublicKey,
    signer: TrustSigner,
    revoked: Option<usize>,
}

struct Progress {
    machine_id: MachineId,
    enrolled: usize,
    applied: Option<usize>,
}

#[derive(Default)]
struct List {
    head: Option<TrustStatementHash>,
    positions: BTreeMap<TrustStatementHash, usize>,
    enrollments: BTreeMap<MachineId, (MachineIdentityKey, usize)>,
    links: BTreeMap<DeviceId, Link>,
    passkeys: Vec<PasskeyEntry>,
}

impl Presence {
    /// A computer connecting out to another one is not thereby reachable itself.
    pub(super) fn include(&mut self, socket: &Connection) {
        if socket.pair.listener() {
            self.machines.insert(socket.pair.machine_id.clone());
        } else if let PeerId::Device { device_id } = &socket.pair.peer {
            self.devices.insert(device_id.clone());
            if socket.flagged() {
                self.displaced.insert(device_id.clone());
            }
        }
    }

    /// Only the last close counts. Bound timestamp writes even under rapid reconnects.
    pub(super) fn note_ends(
        &mut self,
        store: &impl AccountStore,
        user: &str,
        ended: &[Connection],
        clock: Clock,
    ) {
        if ended.is_empty() {
            return;
        }
        let now = match clock() {
            Ok(now) => now,
            Err(error) => {
                log_internal_failure(None, &error);
                return;
            }
        };
        let result = store.write_step(|store| {
            for socket in ended {
                let (sql, id) = match &socket.pair.peer {
                    PeerId::Device { device_id } if !self.devices.contains(device_id) => {
                        if self.last_seen.insert(device_id.clone(), now).is_some() {
                            continue;
                        }
                        (
                            "UPDATE devices SET last_seen_at = ?3 WHERE user_id = ?1 \
                          AND device_id = ?2 AND (last_seen_at IS NULL OR last_seen_at <= ?3 - 60)",
                            device_id.as_str(),
                        )
                    }
                    PeerId::Machine { machine_id }
                        if socket.pair.listener() && !self.machines.contains(machine_id) =>
                    {
                        (
                            "UPDATE machines SET last_connected_at = ?3 WHERE user_id = ?1 \
                         AND machine_id = ?2",
                            machine_id.as_str(),
                        )
                    }
                    _ => continue,
                };
                store.execute(
                    sql,
                    &[
                        SqlValue::Text(user.to_owned()),
                        SqlValue::Text(id.to_owned()),
                        SqlValue::Integer(now.as_second()),
                    ],
                )?;
            }
            Ok::<_, AccountStoreError>(())
        });
        if let Err(error) = result {
            log_internal_failure(None, &error);
        }
    }
}

impl List {
    fn machines(
        &self,
        store: &impl AccountStore,
        user: &str,
    ) -> Result<Vec<(ExportedMachine, Progress)>, AccountStoreError> {
        let mut active = Vec::new();
        for row in read_machines(store, user)? {
            let applied = row
                .applied_statement_head
                .as_ref()
                .and_then(|hash| self.positions.get(hash).copied());
            let machine = row.export()?;
            if let Some((key, enrolled)) = self.enrollments.get(&machine.machine_id)
                && *key == machine.identity_key
            {
                let progress = Progress {
                    machine_id: machine.machine_id.clone(),
                    enrolled: *enrolled,
                    applied,
                };
                active.push((machine, progress));
            }
        }
        Ok(active)
    }

    fn link(&self, row: &ExportedDevice) -> Result<&Link, AccountStoreError> {
        self.links
            .get(&row.device_id)
            .filter(|link| {
                link.key == row.identity_key && link.revoked.is_some() == row.revoked_at.is_some()
            })
            .ok_or_else(|| {
                AccountStoreError::Row(serde::de::Error::custom(
                    "stored device does not match its verified link",
                ))
            })
    }

    fn read(store: &impl AccountStore, user: &str) -> Result<Self, AccountStoreError> {
        let mut list = Self::default();
        let rows = map_chain(store, user, |hash, statement| (hash, statement))?;
        for (position, (hash, statement)) in rows.into_iter().enumerate() {
            list.head = Some(hash.clone());
            list.positions.insert(hash, position);
            match statement {
                TrustStatement::MachineAdded {
                    machine_id,
                    identity_key,
                    ..
                } => {
                    list.enrollments
                        .insert(machine_id, (identity_key, position));
                }
                TrustStatement::MachineRemoved { machine_id, .. } => {
                    list.enrollments.remove(&machine_id);
                }
                TrustStatement::DeviceLinked {
                    device_id,
                    identity_key,
                    signatures,
                    ..
                } => {
                    list.links.insert(
                        device_id,
                        Link {
                            key: identity_key,
                            signer: signer(signatures.as_slice()),
                            revoked: None,
                        },
                    );
                }
                TrustStatement::DeviceRevoked { device_id, .. } => {
                    if let Some(link) = list.links.get_mut(&device_id) {
                        link.revoked = Some(position);
                    }
                }
                TrustStatement::AccountPasskeyAdded {
                    passkey_id,
                    platform,
                    issued_at,
                    signatures,
                    ..
                } => {
                    list.passkeys.push(PasskeyEntry {
                        passkey_id,
                        platform,
                        added_at: issued_at,
                        added_by: signer(signatures.as_slice()),
                    });
                }
                TrustStatement::AccountPasskeyRemoved { passkey_id, .. } => {
                    list.passkeys.retain(|entry| entry.passkey_id != passkey_id);
                }
                // The registration rows carry the current names.
                TrustStatement::MachineRenamed { .. } | TrustStatement::DeviceRenamed { .. } => {}
            }
        }
        Ok(list)
    }
}

/// The machine identities included when confirming a link. The registration must still
/// match the latest trusted addition, including for an offline computer.
pub(in crate::account) fn active_machines(
    store: &impl AccountStore,
    user: &str,
) -> Result<Vec<ExportedMachine>, AccountStoreError> {
    Ok(List::read(store, user)?
        .machines(store, user)?
        .into_iter()
        .map(|(machine, _)| machine)
        .collect())
}

/// The current signed relationship for a device row still shown on this account.
#[derive(PartialEq, Eq)]
pub(super) enum LinkState {
    /// The device can still act on the account.
    Active,
    /// Only the card remains and can be forgotten.
    Revoked,
}

/// Require the current signed key and revocation state to match the stored device.
pub(super) fn link_state(
    store: &impl AccountStore,
    user: &str,
    id: &DeviceId,
) -> Result<Option<LinkState>, AccountStoreError> {
    let Some(row) = read_devices(store, user)?
        .into_iter()
        .find(|row| row.device_id == *id)
    else {
        return Ok(None);
    };
    Ok(Some(
        if List::read(store, user)?.link(&row)?.revoked.is_none() {
            LinkState::Active
        } else {
            LinkState::Revoked
        },
    ))
}

/// Only a current, unrevoked link authorizes a device.
pub(in crate::account) fn is_linked(
    store: &impl AccountStore,
    user: &str,
    id: &DeviceId,
) -> Result<bool, AccountStoreError> {
    Ok(link_state(store, user, id)? == Some(LinkState::Active))
}

/// Resolve an acknowledgement in the same ordering used to show pending revocations.
/// A hash outside this enrollment is unknown. Retries and late arrivals never regress it.
pub(in crate::account) fn advances(
    store: &impl AccountStore,
    user: &str,
    machine_id: &MachineId,
    previous: Option<&TrustStatementHash>,
    proposed: &TrustStatementHash,
) -> Result<Option<bool>, AccountStoreError> {
    let list = List::read(store, user)?;
    let Some((_, enrolled)) = list.enrollments.get(machine_id) else {
        return Ok(None);
    };
    let previous = previous.and_then(|hash| list.positions.get(hash));
    Ok(list
        .positions
        .get(proposed)
        .filter(|position| *position >= enrolled)
        .map(|position| previous.is_none_or(|prior| position > prior)))
}

/// Read the whole account at one writer boundary. A machine created by the first
/// sign-in is visible only once its key has actually opened the chain.
pub(super) fn read_snapshot(
    store: &impl AccountStore,
    user: &str,
    presence: &Presence,
) -> Result<DeviceListSnapshot, AccountStoreError> {
    let list = List::read(store, user)?;
    let mut machines = Vec::new();
    let mut progress = Vec::new();
    for (machine, applied) in list.machines(store, user)? {
        progress.push(applied);
        machines.push(MachineEntry {
            reachable: presence.machines.contains(&machine.machine_id),
            machine_id: machine.machine_id,
            name: machine.name,
            platform: machine.platform,
            service_version: machine.service_version,
            remote_control: machine.remote_control,
            last_seen_at: machine.last_connected_at,
        });
    }
    let mut devices = Vec::new();
    for row in read_devices(store, user)? {
        let link = list.link(&row)?;
        let mut pending = Vec::new();
        if let Some(revoked) = link.revoked {
            for machine in &progress {
                if machine.enrolled < revoked && machine.applied.is_none_or(|head| head < revoked) {
                    pending.push(machine.machine_id.clone());
                }
            }
        }
        let last_seen_at = presence
            .last_seen
            .get(&row.device_id)
            .and_then(|at| WireInstant::from_timestamp(*at))
            .or(row.last_seen_at);
        devices.push(DeviceEntry {
            connected: presence.devices.contains(&row.device_id),
            seen_in_two_places: presence.displaced.contains(&row.device_id),
            device_id: row.device_id,
            name: row.name,
            platform: row.platform,
            app_version: row.app_version,
            last_seen_at,
            linked_at: row.linked_at,
            linked_by: link.signer.clone(),
            revoked_at: row.revoked_at,
            revoke_pending_on_machine_ids: pending,
        });
    }
    let owner = read_user(store, user)?.ok_or_else(|| {
        AccountStoreError::Row(serde::de::Error::custom("missing device list owner"))
    })?;
    Ok(DeviceListSnapshot {
        user_handle: owner.identity_ref.clone(),
        account: owner.account(),
        statement_head: list.head,
        machines,
        devices,
        passkeys: list.passkeys,
    })
}

fn signer(signatures: &[TrustStatementSignature]) -> TrustSigner {
    match signatures
        .first()
        .expect("signed statements require at least one signature")
    {
        TrustStatementSignature::Device { device_id, .. } => TrustSigner::Device {
            device_id: device_id.clone(),
        },
        TrustStatementSignature::Machine { machine_id, .. } => TrustSigner::Machine {
            machine_id: machine_id.clone(),
        },
        TrustStatementSignature::Passkey { passkey_id, .. } => TrustSigner::Passkey {
            passkey_id: passkey_id.clone(),
        },
    }
}
