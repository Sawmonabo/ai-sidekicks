//! What a mode of the daemon's own program answers the command line that started it: one JSON
//! object on its standard output, the mode's result or its refusal in the shape the socket answers
//! one, so the command line reads a mode's refusal the way it reads the service's.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::jsonrpc::message::JsonRpcError;
use crate::jsonrpc::refusal::RefusalCode;
use crate::keychain::KeychainRefusalCause;
use crate::wire::AnyValue;
use crate::wire::record::JsonRecord;

/// The fields of a store refusal from the offline secrets move. The login agent can
/// start again only once the original places of both sign-ins and secrets are confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretsMoveRefusalDetails {
    /// Why the move stopped.
    pub cause: KeychainRefusalCause,
    /// What the move could confirm before answering.
    pub rollback: SecretsMoveRollback,
}

/// How far a refused move got in putting changes back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SecretsMoveRollback {
    /// Nothing moved or all changes were undone.
    Confirmed,
    /// At least one item or sign-in may still be out of place. Preserve both locations.
    Unconfirmed,
}

/// A mode's answer, `{"result": …}` or `{"error": …}` as a JSON-RPC response carries them; the
/// mode exits 0 with a result and 1 with an error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum DaemonModeOutcome<T> {
    /// What the mode did.
    Result(T),
    /// Why it did not: a refusal with its code, or an internal failure with no `data`.
    Error(JsonRpcError),
}

impl<T> DaemonModeOutcome<T> {
    /// The refusal `code` with `message` for a person and `fields` as its `data.fields`.
    pub fn refused(code: RefusalCode, message: String, fields: BTreeMap<String, AnyValue>) -> Self {
        let fields = JsonRecord::new(fields).filter(|record| !record.as_map().is_empty());
        Self::Error(JsonRpcError::refusal(code, message, fields))
    }

    /// A failure inside the mode: `-32603` with `message` and no `data`.
    pub fn failed(message: String) -> Self {
        Self::Error(JsonRpcError::internal(message))
    }
}
