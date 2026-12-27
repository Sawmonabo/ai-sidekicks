//! One pending link per random id. A proposal belongs to the original sign-in
//! and remains readable only by that sign-in and the key that made it.

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::device::{
    DeviceLinkPending, DeviceLinkRedeemResponse, LinkStatement, PairingId, TrustedMachineKey,
};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::trust_statement::{DeviceId, IdentityPublicKey, MachineIdentityKey};
use sidekicks_contracts::wire::list::BoundedVec;

use crate::account::devices::snapshot::{active_machines, is_linked};
use crate::account::records::read_devices;
use crate::account::token::refresh_family::live_family;
use crate::account_store::{AccountStore, AccountStoreError, SqlValue};

#[derive(Deserialize)]
pub(super) struct Pairing {
    pub(super) user_id: String,
    pub(super) owner_family_id: String,
    family_key: String,
    pub(super) family_id: String,
    machine_id: Option<MachineId>,
    device_id: Option<DeviceId>,
    pub(super) expires_at: i64,
    proposal: Option<String>,
    pub(super) statement: Option<String>,
    pub(super) access_jti: Option<String>,
    pub(super) claimed_at: Option<i64>,
}

impl Pairing {
    pub(super) fn read(
        store: &impl AccountStore,
        id: &PairingId,
        now: Timestamp,
    ) -> Result<Option<Self>, AccountStoreError> {
        let Some(row) = store
            .query::<Self>(
                "SELECT f.user_id, COALESCE(p.confirmed_by, p.family_id) AS owner_family_id, \
                 p.family_id, f.cnf_jkt AS family_key, f.machine_id, f.device_id, \
                 p.expires_at, p.proposal, p.statement, p.access_jti, p.claimed_at \
                 FROM device_links p JOIN refresh_token_families f ON f.family_id = p.family_id \
                 WHERE p.pairing_id = ?1 AND p.expires_at > ?2",
                &[
                    SqlValue::Text(id.as_str().to_owned()),
                    SqlValue::Integer(now.as_second()),
                ],
            )?
            .pop()
        else {
            return Ok(None);
        };
        if row.statement.is_none()
            && live_family(store, &row.family_id, &row.user_id, &row.family_key, None)?.is_none()
        {
            return Ok(None);
        }
        Ok(Some(row))
    }

    pub(super) fn receipt(&self) -> Result<Option<LinkStatement>, AccountStoreError> {
        Ok(self
            .statement
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?)
    }

    pub(super) fn pending(&self) -> Result<DeviceLinkPending, AccountStoreError> {
        Ok(match &self.proposal {
            Some(proposal) => serde_json::from_str(proposal)?,
            None => DeviceLinkPending::Waiting {},
        })
    }

    pub(super) fn comparison(
        &self,
        store: &impl AccountStore,
    ) -> Result<Option<DeviceLinkRedeemResponse>, AccountStoreError> {
        comparison(
            store,
            &self.user_id,
            self.machine_id.as_ref(),
            self.device_id.as_ref(),
        )
    }
}

/// Only keys that are still active in both registration and signed history
/// enter either participant's comparison.
pub(super) fn comparison(
    store: &impl AccountStore,
    user: &str,
    machine_id: Option<&MachineId>,
    device_id: Option<&DeviceId>,
) -> Result<Option<DeviceLinkRedeemResponse>, AccountStoreError> {
    let mut machines = active_machines(store, user)?;
    machines.sort_by(|left, right| left.machine_id.cmp(&right.machine_id));
    let (linking_name, linking_key) = match (machine_id, device_id) {
        (Some(id), None) => {
            let Some(owner) = machines.iter().find(|m| m.machine_id == *id) else {
                return Ok(None);
            };
            let MachineIdentityKey::Ed25519 { public_key } = &owner.identity_key;
            (
                owner.name.clone(),
                IdentityPublicKey::Ed25519 {
                    public_key: public_key.clone(),
                },
            )
        }
        (None, Some(id)) if is_linked(store, user, id)? => {
            let Some(owner) = read_devices(store, user)?
                .into_iter()
                .find(|d| d.device_id == *id)
            else {
                return Ok(None);
            };
            (owner.name, owner.identity_key)
        }
        _ => return Ok(None),
    };
    let keys = machines
        .into_iter()
        .map(|machine| TrustedMachineKey {
            machine_id: machine.machine_id,
            identity_key: machine.identity_key,
        })
        .collect();
    Ok(
        BoundedVec::new(keys).map(|machine_keys| DeviceLinkRedeemResponse {
            linking_name,
            linking_key,
            machine_keys,
        }),
    )
}
