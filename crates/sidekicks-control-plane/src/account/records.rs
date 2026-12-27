//! Public account rows shared by export and the live Devices list. Neither read exposes
//! push addresses, credentials or connection secrets.

use serde::Deserialize;
use serde_with::serde_as;
use sidekicks_contracts::account::methods::{ExportedDevice, ExportedMachine};
use sidekicks_contracts::device::AppVersion;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::trust_statement::{
    DeviceId, IdentityKeyAlgorithm, IdentityPublicKey, MachineIdentityKey, PlatformDescription,
    TrustName, TrustStatementHash,
};
use sidekicks_contracts::wire::base64::Base64Array;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;

use crate::account_store::{AccountStore, AccountStoreError, SqlValue};

const MACHINES_SQL: &str = "SELECT machine_id, public_key, name, platform, service_version, \
     remote_control, applied_statement_head, \
     strftime('%Y-%m-%dT%H:%M:%fZ', registered_at, 'unixepoch') AS registered_at, \
     strftime('%Y-%m-%dT%H:%M:%fZ', last_connected_at, 'unixepoch') AS last_connected_at \
     FROM machines WHERE user_id = ?1 ORDER BY machines.registered_at, machine_id";

const DEVICES_SQL: &str = "SELECT device_id, public_key, key_algorithm, name, kind, \
     platform, app_version, \
     strftime('%Y-%m-%dT%H:%M:%fZ', linked_at, 'unixepoch') AS linked_at, \
     strftime('%Y-%m-%dT%H:%M:%fZ', last_seen_at, 'unixepoch') AS last_seen_at, \
     strftime('%Y-%m-%dT%H:%M:%fZ', revoked_at, 'unixepoch') AS revoked_at \
     FROM devices WHERE user_id = ?1 ORDER BY devices.linked_at, device_id";

/// A hosted registration and its last applied statement, independent of relay presence.
#[serde_as]
#[derive(Deserialize)]
pub(super) struct Machine {
    /// The head acknowledged by this enrollment, if any.
    pub(super) applied_statement_head: Option<TrustStatementHash>,
    machine_id: MachineId,
    #[serde_as(as = "serde_with::Bytes")]
    public_key: Vec<u8>,
    name: TrustName,
    platform: PlatformDescription,
    service_version: AppVersion,
    remote_control: i64,
    registered_at: WireInstant,
    last_connected_at: Option<WireInstant>,
}

#[serde_as]
#[derive(Deserialize)]
struct Device {
    device_id: DeviceId,
    #[serde_as(as = "serde_with::Bytes")]
    public_key: Vec<u8>,
    key_algorithm: IdentityKeyAlgorithm,
    name: TrustName,
    kind: FreeFormText<{ usize::MAX }>,
    platform: PlatformDescription,
    app_version: Option<AppVersion>,
    linked_at: WireInstant,
    last_seen_at: Option<WireInstant>,
    revoked_at: Option<WireInstant>,
}

/// Read just this account's machines. A damaged row fails the whole list.
pub(super) fn read_machines<S: AccountStore>(
    store: &S,
    user: &str,
) -> Result<Vec<Machine>, AccountStoreError> {
    store.query(MACHINES_SQL, &[SqlValue::Text(user.to_owned())])
}

/// Read just this account's devices, including revoked rows. A damaged row fails the list.
pub(super) fn read_devices<S: AccountStore>(
    store: &S,
    user: &str,
) -> Result<Vec<ExportedDevice>, AccountStoreError> {
    store
        .query::<Device>(DEVICES_SQL, &[SqlValue::Text(user.to_owned())])?
        .into_iter()
        .map(Device::export)
        .collect()
}

impl Machine {
    /// Decode the enrolled public key, rejecting a malformed row.
    pub(super) fn export(self) -> Result<ExportedMachine, AccountStoreError> {
        Ok(ExportedMachine {
            machine_id: self.machine_id,
            identity_key: MachineIdentityKey::Ed25519 {
                public_key: key(self.public_key)?,
            },
            name: self.name,
            platform: self.platform,
            service_version: self.service_version,
            remote_control: self.remote_control == 1,
            registered_at: self.registered_at,
            last_connected_at: self.last_connected_at,
        })
    }
}

impl Device {
    fn export(self) -> Result<ExportedDevice, AccountStoreError> {
        let identity_key = match self.key_algorithm {
            IdentityKeyAlgorithm::P256 => IdentityPublicKey::P256 {
                public_key: key(self.public_key)?,
            },
            IdentityKeyAlgorithm::Ed25519 => IdentityPublicKey::Ed25519 {
                public_key: key(self.public_key)?,
            },
        };
        Ok(ExportedDevice {
            device_id: self.device_id,
            identity_key,
            name: self.name,
            kind: self.kind,
            platform: self.platform,
            app_version: self.app_version,
            linked_at: self.linked_at,
            last_seen_at: self.last_seen_at,
            revoked_at: self.revoked_at,
        })
    }
}

fn key<const N: usize>(bytes: Vec<u8>) -> Result<Base64Array<N>, AccountStoreError> {
    bytes.try_into().map(Base64Array::new).map_err(|_| {
        AccountStoreError::Row(serde::de::Error::custom(
            "stored identity key has the wrong length",
        ))
    })
}
