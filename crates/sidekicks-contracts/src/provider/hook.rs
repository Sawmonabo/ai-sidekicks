//! The method a provider's hook calls the daemon with: the daemon's own program, running in its
//! `hook provider` mode, passes a provider's hook input on and prints the driver's answer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::method::methods;
use crate::provider::id::ProviderId;
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::text::{FreeFormText, NulFreeText};

ts_constants! {
    /// The longest hook event name a provider's hook command passes.
    pub const PROVIDER_HOOK_EVENT_MAX_LEN: usize = 64;
}

/// One hook call: the provider whose hook ran, the event its command line names, and the input
/// the provider wrote on the hook's standard input, in the provider's own shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderHookCallParams {
    /// The provider whose driver answers.
    pub provider: ProviderId,
    /// The hook event, in the provider's own word.
    pub event: FreeFormText<PROVIDER_HOOK_EVENT_MAX_LEN>,
    /// The provider's hook input, read tolerant by its driver.
    pub input: Map<String, Value>,
}

/// The driver's answer to one hook call: the text the provider reads on the hook's standard
/// output, empty where the call goes on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderHookCallResult {
    /// What the hook prints.
    pub output: NulFreeText<{ usize::MAX }>,
}

methods! {
    /// The `provider.hook.*` method, the one a connection a provider's hook opened may call beside
    /// the ping.
    pub const PROVIDER_HOOK_METHOD_DESCRIPTORS = [
        /// Answers one provider hook call through the provider's driver.
        ProviderHookCall = query "provider.hook.call" {
            mutating: false,
            params: ProviderHookCallParams,
            result: ProviderHookCallResult,
            refusals: [ProviderNotFound],
        },
    ];
}

/// The TypeScript module of the provider hook method.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/hook",
    doc: "The `provider.hook.call` method: a provider's hook answered through its driver.",
    definitions: &[
        Definition::read::<ProviderHookCallParams>(),
        Definition::sent::<ProviderHookCallResult>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PROVIDER_HOOK_METHOD_DESCRIPTORS],
};
