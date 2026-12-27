//! The hosted account's name, chain opening and export.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::oauth::OAUTH_REVOKED_TOKEN_MAX_LEN;
use crate::device::DeviceEntry;
use crate::jsonrpc::byte_length::fits_budget;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::UserId;
use crate::trust_statement::{AccountPasskeyAddedStatement, MachineAddedStatement};
use crate::typescript::{Definition, TypeScriptModule};
use crate::webauthn::ceremony::CEREMONY_PART_MAX_LEN;
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

/// The 1 MiB OAuth reply must fit a later sign-in too. Reserve the two tokens,
/// four base64url assertion parts and one more part for the first passkey's id,
/// public key, labels, fixed fields and JSON framing. A joining machine's
/// statement replaces that proof and needs less space.
pub(crate) const ACCOUNT_NAME_JSON_BYTES: usize =
    1024 * 1024 - 2 * OAUTH_REVOKED_TOKEN_MAX_LEN - 5 * CEREMONY_PART_MAX_LEN;

/// Apply the same encoded limit to names supplied at creation and on later edits.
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

/// The account record and its device list; reading them changes nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccountExportResponse {
    /// The account.
    #[garde(dive)]
    pub account: AccountRecord,
    /// Its devices.
    #[garde(dive)]
    pub devices: Vec<DeviceEntry>,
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
        /// The account record and its device list.
        AccountExport = query "account.export" {
            mutating: false,
            params: EmptyPayload,
            result: AccountExportResponse,
            refusals: [],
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
        Definition::read::<AccountExportResponse>(),
    ],
    constants: &[],
    method_tables: &[&ACCOUNT_METHOD_DESCRIPTORS],
};
