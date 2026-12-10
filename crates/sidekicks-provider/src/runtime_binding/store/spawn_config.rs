//! The reader of a binding's stored spawn record: the build's path and the legs a resume reads.

use serde_json::Value;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_store::database::stored_column::{StoredJsonFault, parse_stored_json_object};

use super::{RESOLVED_EXECUTABLE_PATH_MEMBER, RuntimeBindingSpawnConfig, StoredBindingUnreadable};

/// Why the stored spawn record does not read.
#[derive(Debug, thiserror::Error)]
enum SpawnConfigFault {
    /// It is not a JSON object.
    #[error("the spawn record is not a JSON object")]
    NotAnObject(#[source] StoredJsonFault),
    /// It names no build path as text.
    #[error("the spawn record names no build path")]
    ExecutablePathMissing,
    /// A leg does not read as its type, or a member is no leg.
    #[error("a member of the spawn record is not a leg it holds")]
    Legs(#[source] StoredJsonFault),
}

/// The build's path and the legs of a stored spawn record; a record with no path, or with a member
/// no leg names, does not read.
pub(super) fn parse_spawn_config(
    binding_id: &RuntimeBindingId,
    text: &str,
) -> Result<(String, RuntimeBindingSpawnConfig), StoredBindingUnreadable> {
    let unreadable = |fault: SpawnConfigFault| StoredBindingUnreadable {
        binding_id: binding_id.clone(),
        column: "spawn_config",
        cause: Some(Box::new(fault)),
    };
    let mut record = parse_stored_json_object(text)
        .map_err(|fault| unreadable(SpawnConfigFault::NotAnObject(fault)))?;
    let Some(Value::String(resolved_executable_path)) =
        record.remove(RESOLVED_EXECUTABLE_PATH_MEMBER)
    else {
        return Err(unreadable(SpawnConfigFault::ExecutablePathMissing));
    };
    let spawn_config = serde_json::from_value(Value::Object(record))
        .map_err(|error| unreadable(SpawnConfigFault::Legs(error.into())))?;
    Ok((resolved_executable_path, spawn_config))
}
