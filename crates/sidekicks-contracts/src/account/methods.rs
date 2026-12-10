//! The hosted account's export, a procedure the control plane serves: what it keeps for the
//! person, which the data export writes as `hosted-account.json`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::device::DeviceEntry;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::UserId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::instant::WireInstant;
use crate::wire::text::FreeFormText;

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
    /// The hosted account's procedure the control plane serves.
    pub const ACCOUNT_METHOD_DESCRIPTORS = [
        /// The account record and its device list.
        AccountExport = query "account.export" {
            mutating: false,
            params: EmptyPayload,
            result: AccountExportResponse,
            refusals: [],
        },
    ];
}

/// The TypeScript module of the hosted account's export. Every method's params and result is
/// checked, as a method type is.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "account/methods",
    doc: "The hosted account's export, a procedure the control plane serves: what it keeps for \
          the person.",
    definitions: &[
        Definition::read::<AccountRecord>(),
        Definition::read::<AccountExportResponse>(),
    ],
    constants: &[],
    method_tables: &[&ACCOUNT_METHOD_DESCRIPTORS],
};
