//! A single snapshot of the signed-in user's public account records.
//! Connection state, push addresses and credential material stay out of it.

use axum::Json;
use axum::extract::{Extension, State};
use serde::Deserialize;
use serde_with::serde_as;
use sidekicks_contracts::account::methods::{
    AccountExportResponse, AccountRecord, ExportedDevice, ExportedMachine, ExportedPasskey,
};
use sidekicks_contracts::device::AppVersion;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::trust_statement::{
    DeviceId, IdentityKeyAlgorithm, IdentityPublicKey, MachineIdentityKey, PlatformDescription,
    TrustName,
};
use sidekicks_contracts::wire::base64::Base64Array;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;

use super::{AccountRoutes, RouteOutcome, settle};
use crate::account_store::{AccountStore, AccountStoreError, SharedAccountStore, SqlValue};
use crate::server::received_json::ReceivedJson;
use crate::server::router::{AuthenticationFault, ControlPlaneRefusal, RequestId, SignedInUser};

const ACCOUNT_SQL: &str = "SELECT id AS userId, display_name AS displayName, \
     strftime('%Y-%m-%dT%H:%M:%fZ', created_at, 'unixepoch') AS createdAt \
     FROM users WHERE id = ?1";

const MACHINES_SQL: &str = "SELECT machine_id, public_key, name, platform, service_version, \
     remote_control, \
     strftime('%Y-%m-%dT%H:%M:%fZ', registered_at, 'unixepoch') AS registered_at, \
     strftime('%Y-%m-%dT%H:%M:%fZ', last_connected_at, 'unixepoch') AS last_connected_at \
     FROM machines WHERE user_id = ?1 ORDER BY machines.registered_at, machine_id";

const DEVICES_SQL: &str = "SELECT device_id, public_key, key_algorithm, name, kind, platform, app_version, \
     strftime('%Y-%m-%dT%H:%M:%fZ', linked_at, 'unixepoch') AS linked_at, \
     strftime('%Y-%m-%dT%H:%M:%fZ', last_seen_at, 'unixepoch') AS last_seen_at, \
     strftime('%Y-%m-%dT%H:%M:%fZ', revoked_at, 'unixepoch') AS revoked_at \
     FROM devices WHERE user_id = ?1 ORDER BY devices.linked_at, device_id";

const PASSKEYS_SQL: &str = "SELECT credential_id AS credentialId, provider_name AS providerName, \
     strftime('%Y-%m-%dT%H:%M:%fZ', registered_at, 'unixepoch') AS registeredAt, \
     strftime('%Y-%m-%dT%H:%M:%fZ', last_used_at, 'unixepoch') AS lastUsedAt \
     FROM webauthn_credentials WHERE user_id = ?1 ORDER BY registered_at, credential_id";

/// Read only rows owned by the grant verified in this step, including revoked devices.
pub(super) async fn export_account<S: SharedAccountStore, V, L>(
    State(routes): State<AccountRoutes<S, V, L>>,
    request_id: Option<Extension<RequestId>>,
    caller: SignedInUser,
    ReceivedJson(EmptyPayload {}): ReceivedJson<EmptyPayload>,
) -> Result<Json<AccountExportResponse>, ControlPlaneRefusal> {
    let outcome = caller
        .run_step(
            &routes.store,
            |store, caller| -> RouteOutcome<AccountExportResponse> {
                let user = [SqlValue::Text(caller.claims.user_id.clone())];
                let Some(account) = store.query::<AccountRecord>(ACCOUNT_SQL, &user)?.pop() else {
                    return Ok(Err(ControlPlaneRefusal::Unauthenticated(
                        AuthenticationFault::TokenInvalid,
                    )));
                };
                let machines = store
                    .query::<Machine>(MACHINES_SQL, &user)?
                    .into_iter()
                    .map(Machine::export)
                    .collect::<Result<_, _>>()?;
                let devices = store
                    .query::<Device>(DEVICES_SQL, &user)?
                    .into_iter()
                    .map(Device::export)
                    .collect::<Result<_, _>>()?;
                let passkeys = store.query::<ExportedPasskey>(PASSKEYS_SQL, &user)?;
                Ok(Ok(AccountExportResponse {
                    account,
                    machines,
                    devices,
                    passkeys,
                }))
            },
        )
        .await;
    settle(request_id.as_deref(), outcome).map(Json)
}

#[serde_as]
#[derive(Deserialize)]
struct Machine {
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

impl Machine {
    fn export(self) -> Result<ExportedMachine, AccountStoreError> {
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
