//! Whether the desktop can write to the same conversation as an independent client.
//! The provider's reported activity is a separate fact. Even an idle writer holds its turn.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::typescript::{Definition, TypeScriptModule};

/// The current owner's effect on a desktop write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ConversationWriter {
    /// No independent writer holds this conversation.
    Available,
    /// Another live process owns this conversation.
    External,
    /// The desktop is comparing the released record with its saved history.
    Reconciling,
    /// The provider record is damaged, missing or incompatible with continuation.
    HistoryUnavailable,
    /// Both records are preserved while a person chooses how to continue.
    Diverged,
    /// The original writer or its home could not be verified.
    Unverified,
}

/// The TypeScript contract for conversation write access.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/ownership",
    doc: "Which client can write to a conversation.",
    definitions: &[Definition::read::<ConversationWriter>()],
    constants: &[],
    method_tables: &[],
};
