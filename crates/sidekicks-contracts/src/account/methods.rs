//! The hosted account's name, chain opening and export.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::oauth::OAUTH_REVOKED_TOKEN_MAX_LEN;
use crate::device::AppVersion;
use crate::jsonrpc::byte_length::fits_budget;
use crate::machine::id::MachineId;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::UserId;
use crate::trust_statement::{
    AccountPasskeyAddedStatement, DeviceId, IdentityPublicKey, MachineAddedStatement,
    MachineIdentityKey, PasskeyId, PlatformDescription, TrustName,
};
use crate::typescript::{Definition, TypeScriptModule};
use crate::webauthn::ceremony::CEREMONY_PART_MAX_LEN;
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;
use crate::wire::{NullableSchema, nullable};

/// The 1 MiB OAuth reply must fit a later sign-in too. Reserve the two tokens,
/// four base64url assertion parts and one more part for the first passkey's id,
/// public key, labels, fixed fields and JSON framing. A joining machine's
/// statement replaces that proof and needs less space.
pub(crate) const ACCOUNT_NAME_JSON_BYTES: usize =
    1024 * 1024 - 2 * OAUTH_REVOKED_TOKEN_MAX_LEN - 5 * CEREMONY_PART_MAX_LEN;

/// Apply the same encoded limit to names supplied at creation and on later edits.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "garde passes a check's context by reference"
)]
pub(crate) fn fits_token_reply<T: Serialize>(name: &T, (): &()) -> garde::Result {
    fits_budget(name, ACCOUNT_NAME_JSON_BYTES)
}

/// The signed-in machine's opening of the account's chain under its enrolled identity key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountChainOpenRequest {
    /// The first machine, signed by its own key.
    #[garde(dive)]
    pub machine_added: MachineAddedStatement,
    /// The first passkey, signed by that machine.
    #[garde(dive)]
    pub passkey_added: AccountPasskeyAddedStatement,
}

/// The hosted identity of the signed-in person. Presence belongs to the device listing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountReadResponse {
    /// The identity on the issuing relay.
    pub user_id: UserId,
    /// The name chosen by the person.
    pub display_name: FreeFormText<{ usize::MAX }>,
}

/// A name change has no target field. The verified credential selects the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountNameUpdateRequest {
    /// The replacement name.
    #[schemars(extend("maxJsonBytes" = ACCOUNT_NAME_JSON_BYTES))]
    #[garde(custom(fits_token_reply))]
    pub display_name: FreeFormText<{ usize::MAX }>,
}

/// The control plane's receipt for changing the name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountNameUpdateResponse {
    /// When the control plane made the change.
    #[garde(dive)]
    pub updated_at: WireInstant,
}

/// The account's own record, as the control plane keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AccountRecord {
    /// The person.
    pub user_id: UserId,
    /// When the account was made.
    #[garde(dive)]
    pub created_at: WireInstant,
    /// The person's display name.
    pub display_name: FreeFormText<{ usize::MAX }>,
}

/// The hosted machine registration, independent of whether the machine is online.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ExportedMachine {
    /// Registered machine id.
    pub machine_id: MachineId,
    /// Public signing key.
    pub identity_key: MachineIdentityKey,
    /// The machine's chosen name.
    pub name: TrustName,
    /// Platform recorded at registration.
    pub platform: PlatformDescription,
    /// The registered service version.
    pub service_version: AppVersion,
    /// Whether this account currently allows Remote Control for the machine.
    pub remote_control: bool,
    /// When the machine registered.
    #[garde(dive)]
    pub registered_at: WireInstant,
    /// Most recent stored connection time, if any.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub last_connected_at: Option<WireInstant>,
}

/// A device retained by the account, including any recorded revocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ExportedDevice {
    /// Linked device id.
    pub device_id: DeviceId,
    /// Public signing key.
    pub identity_key: IdentityPublicKey,
    /// Device name.
    pub name: TrustName,
    /// Kind of device, as recorded at linking.
    pub kind: FreeFormText<{ usize::MAX }>,
    /// Platform recorded at linking.
    pub platform: PlatformDescription,
    /// The app version, when reported.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<AppVersion>")]
    pub app_version: Option<AppVersion>,
    /// When it joined.
    #[garde(dive)]
    pub linked_at: WireInstant,
    /// The last recorded contact, if any.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub last_seen_at: Option<WireInstant>,
    /// When this device was revoked, if applicable.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub revoked_at: Option<WireInstant>,
}

/// Public registration metadata only. The credential's key and counter stay with the verifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ExportedPasskey {
    /// The public credential id.
    pub credential_id: PasskeyId,
    /// The authenticator provider when the registration identified one.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<PlatformDescription>")]
    pub provider_name: Option<PlatformDescription>,
    /// When the account registered this passkey.
    #[garde(dive)]
    pub registered_at: WireInstant,
    /// The most recent recorded sign-in with it.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub last_used_at: Option<WireInstant>,
}

/// The four stored parts of the caller's hosted account, captured in one read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountExportResponse {
    /// The account.
    #[garde(dive)]
    pub account: AccountRecord,
    /// Registered computers.
    #[garde(dive)]
    pub machines: Vec<ExportedMachine>,
    /// Linked devices.
    #[garde(dive)]
    pub devices: Vec<ExportedDevice>,
    /// Registered passkeys.
    #[garde(dive)]
    pub passkeys: Vec<ExportedPasskey>,
}

methods! {
    /// The hosted account's procedures the control plane serves.
    pub const ACCOUNT_METHOD_DESCRIPTORS = [
        /// Opens the account's trust chain once with its first machine and first passkey.
        AccountChainOpen = mutation "account.chain.open" {
            mutating: true,
            params: AccountChainOpenRequest,
            result: EmptyPayload,
            refusals: [AccountChainAlreadyOpen, DeviceStatementRefused],
        },
        /// Reads the account that signed the request.
        AccountRead = query "account.read" {
            mutating: false,
            params: EmptyPayload,
            result: AccountReadResponse,
            refusals: [AccountNotSignedIn, RelayConnectionFailed, RelayRateLimited],
        },
        /// Changes the signed-in person's name.
        AccountNameUpdate = mutation "account.name.update" {
            mutating: true,
            params: AccountNameUpdateRequest,
            result: AccountNameUpdateResponse,
            refusals: [AccountNotSignedIn, RelayConnectionFailed, RelayRateLimited],
        },
        /// Stored account, machine, device and passkey records.
        AccountExport = query "account.export" {
            mutating: false,
            params: EmptyPayload,
            result: AccountExportResponse,
            refusals: [AuthTokenExpired, AuthTokenInvalid, AuthDpopMismatch],
        },
    ];
}

/// The TypeScript module of the hosted account's name, chain opening and export.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "account/methods",
    doc: "The hosted account's name, chain opening and export.",
    definitions: &[
        Definition::read::<AccountChainOpenRequest>(),
        Definition::read::<AccountReadResponse>(),
        Definition::read::<AccountNameUpdateRequest>(),
        Definition::read::<AccountNameUpdateResponse>(),
        Definition::read::<AccountRecord>(),
        Definition::read::<ExportedMachine>(),
        Definition::read::<ExportedDevice>(),
        Definition::read::<ExportedPasskey>(),
        Definition::read::<AccountExportResponse>(),
    ],
    constants: &[],
    method_tables: &[&ACCOUNT_METHOD_DESCRIPTORS],
};
