//! The fields a `daemon.limitExceeded` refusal carries.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The longest name of a limit a `daemon.limitExceeded` refusal reports.
    pub const RESOURCE_LABEL_MAX_LEN: usize = 128;
    /// The longest message a refusal carries: well above any readable message, still bounded.
    pub const ERROR_MESSAGE_MAX_LEN: usize = 8192;
}

/// A `daemon.limitExceeded` refusal's fields: the name of the limit that tripped, its ceiling
/// and the count that passed it. The screen says the limit was reached in words and draws no
/// figure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DaemonLimitExceededFields {
    /// The limit's name.
    pub resource: FreeFormText<RESOURCE_LABEL_MAX_LEN>,
    /// The limit's ceiling.
    pub limit: SafeInt<0>,
    /// The count that passed it.
    pub current: SafeInt<0>,
}

/// The TypeScript module of the refusals' fields.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "error",
    doc: "The fields a `daemon.limitExceeded` refusal carries.",
    definitions: &[Definition::read::<DaemonLimitExceededFields>()],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
