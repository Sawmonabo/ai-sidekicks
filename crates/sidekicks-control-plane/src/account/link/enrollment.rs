//! A signed enrollment must describe exactly the keys and name the person
//! compared. Both passkey and two-client enrollments record devices here.

use jiff::Timestamp;
use sidekicks_contracts::device::link::proof::valid_keys;
use sidekicks_contracts::device::{
    AppVersion, DeviceLinkRedeemRequest, LinkHost, LinkRecipient, LinkStatement,
};
use sidekicks_contracts::trust_statement::{
    DeviceLinkedStatement, IdentityPublicKey, MachineIdentityKey,
};

use crate::account::machine;
use crate::account::token::issuer::FamilyOwner;
use crate::account_store::{AccountStore, AccountStoreError, SqlValue};

pub(super) fn register<'a>(
    store: &impl AccountStore,
    user: &str,
    signed: &'a LinkStatement,
    proposal: &DeviceLinkRedeemRequest,
    now: Timestamp,
) -> Result<Option<FamilyOwner<'a>>, AccountStoreError> {
    match signed {
        LinkStatement::Device(device) => register_device(
            store,
            user,
            device,
            proposal.kind,
            &proposal.app_version,
            now,
        ),
        LinkStatement::Machine(added) => {
            let id = added.machine_id.as_str();
            if machine::registered_key(store, id)?.is_some() {
                return Ok(None);
            }
            let MachineIdentityKey::Ed25519 { public_key } = &added.identity_key;
            machine::enroll(
                store,
                user,
                id,
                machine::Registration {
                    public_key: public_key.as_bytes().to_vec(),
                    name: added.name.as_str().to_owned(),
                    platform: proposal.platform.as_str().to_owned(),
                    version: proposal.app_version.as_str().to_owned(),
                },
                now,
            )?;
            Ok(Some(FamilyOwner::Machine(id)))
        }
    }
}

/// The signature and predecessor have already been checked. Never replace
/// an existing enrollment, including a revoked one.
pub(in crate::account) fn register_device<'a>(
    store: &impl AccountStore,
    user: &str,
    device: &'a DeviceLinkedStatement,
    kind: LinkHost,
    version: &AppVersion,
    now: Timestamp,
) -> Result<Option<FamilyOwner<'a>>, AccountStoreError> {
    let id = device.device_id.as_str();
    if kind == LinkHost::Desktop {
        return Ok(None);
    }
    if !valid_keys(
        &LinkRecipient::Device {
            device_id: device.device_id.clone(),
        },
        &device.identity_key,
        &device.channel_key,
    ) {
        return Ok(None);
    }
    let (algorithm, key) = match &device.identity_key {
        IdentityPublicKey::P256 { public_key } => ("p256", public_key.as_bytes().to_vec()),
        IdentityPublicKey::Ed25519 { public_key } => ("ed25519", public_key.as_bytes().to_vec()),
    };
    let kind = serde_json::to_value(kind)?;
    let added = store.query::<serde_json::Value>(
        "INSERT INTO devices (device_id, user_id, public_key, key_algorithm, kind, \
         platform, name, app_version, linked_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
         ON CONFLICT(device_id) DO NOTHING RETURNING device_id",
        &[
            SqlValue::Text(id.to_owned()),
            SqlValue::Text(user.to_owned()),
            SqlValue::Blob(key),
            SqlValue::Text(algorithm.to_owned()),
            SqlValue::Text(
                kind.as_str()
                    .expect("a host kind writes as text")
                    .to_owned(),
            ),
            SqlValue::Text(device.platform.as_str().to_owned()),
            SqlValue::Text(device.name.as_str().to_owned()),
            SqlValue::Text(version.as_str().to_owned()),
            SqlValue::Integer(now.as_second()),
        ],
    )?;
    Ok((!added.is_empty()).then_some(FamilyOwner::Device(id)))
}
