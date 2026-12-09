//! The level a new Codex session starts at, read from Codex's own settings for the session's
//! folder: `config/read` with the folder as `cwd` on the account's Codex home, so Codex resolves
//! its own layers and names the layer that set each key. A key set only by Codex's packaged
//! defaults counts as unset; with none of the three set the session starts at YOLO.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_provider::driver::session_control::StartingLevel;

use crate::config_read::permission_profiles::SANDBOX_MODE_KEY;
use crate::config_read::{CodexConfigRead, read_codex_config};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

/// The two keys a level is read from beside `sandbox_mode`.
const APPROVAL_POLICY_KEY: &str = "approval_policy";
const APPROVALS_REVIEWER_KEY: &str = "approvals_reviewer";

/// The layer of Codex's packaged defaults, whose values count as unset.
const PACKAGED_DEFAULTS_LAYER: &str = "packagedDefaults";

// The effective values the level is read from.
#[derive(Deserialize)]
struct ConfigValues {
    sandbox_mode: Option<String>,
    // A string, or a granular table of the asks it lets through.
    approval_policy: Option<Value>,
    approvals_reviewer: Option<String>,
}

/// The level and mode a new session in `working_folder` starts at, as Codex's own settings for
/// the folder on `service`, the account's home's, set them; always in Build, since no
/// setting starts Codex planning. Fails as the read fails, and with `CodexError::Transport` for a
/// reply it cannot read.
pub(crate) async fn read_codex_starting_level(
    service: &CodexService,
    working_folder: &Path,
) -> Result<StartingLevel, CodexError> {
    service
        .ensure_started(service.dependencies().startup_timeout)
        .await?;
    let read = read_codex_config(&*service.connection()?, Some(working_folder), true).await?;
    Ok(StartingLevel {
        level: compose_starting_level(&read),
        session_mode: SessionMode::Build,
    })
}

// The level the effective values give, or YOLO when no layer past the packaged defaults sets any
// of them; a combination no level matches gives the nearest more careful one.
fn compose_starting_level(read: &CodexConfigRead<ConfigValues>) -> PermissionLevel {
    let is_set = |key: &str| {
        read.origins
            .get(key)
            .is_some_and(|origin| origin.name.kind != PACKAGED_DEFAULTS_LAYER)
    };
    if ![
        SANDBOX_MODE_KEY,
        APPROVAL_POLICY_KEY,
        APPROVALS_REVIEWER_KEY,
    ]
    .into_iter()
    .any(is_set)
    {
        return PermissionLevel::Yolo;
    }
    let values = &read.config;
    match values.sandbox_mode.as_deref() {
        Some("danger-full-access") => PermissionLevel::Yolo,
        Some("workspace-write") => match values.approval_policy.as_ref().and_then(Value::as_str) {
            Some("never") => PermissionLevel::Sandboxed,
            // Asking on every untrusted command is more careful than any level that writes.
            Some("untrusted") => PermissionLevel::Readonly,
            // On request, or a granular table of the asks it lets through.
            _ if values.approvals_reviewer.as_deref() == Some("auto_review") => {
                PermissionLevel::Reviewed
            }
            _ => PermissionLevel::Ask,
        },
        // Read-only, and a mode Codex added since, which no level is known to match.
        _ => PermissionLevel::Readonly,
    }
}
