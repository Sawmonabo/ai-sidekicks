//! The hosted account's chain opening and the export of what the control plane keeps.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::device::DeviceEntry;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::UserId;
use crate::trust_statement::{AccountPasskeyAddedStatement, MachineAddedStatement};
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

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
        /// The account record and its device list.
        AccountExport = query "account.export" {
            mutating: false,
            params: EmptyPayload,
            result: AccountExportResponse,
            refusals: [],
        },
    ];
}

/// The TypeScript module of the hosted account's chain opening and export.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "account/methods",
    doc: "The hosted account's chain opening and export.",
    definitions: &[
        Definition::read::<AccountChainOpenRequest>(),
        Definition::read::<AccountRecord>(),
        Definition::read::<AccountExportResponse>(),
    ],
    constants: &[],
    method_tables: &[&ACCOUNT_METHOD_DESCRIPTORS],
};
