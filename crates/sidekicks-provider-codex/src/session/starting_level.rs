//! The level a new Codex session starts at, read from the person's own Codex settings for the
//! session's folder: `config/read` with the folder as `cwd` and its layers on a service on the
//! person's own Codex folder, so Codex resolves its own layers, the project's under the person's
//! own trust, and names the layer that set each key. Where the enabled layers select the permission
//! profiles, the level is that of the built-in profile `default_permissions` resolves to through
//! each `extends`; otherwise it is `sandbox_mode`'s. With none of `sandbox_mode`,
//! `default_permissions`, `approval_policy` and `approvals_reviewer` set by a layer the session
//! starts at YOLO. Where Codex refuses the read, the session starts Read-only, the most careful
//! level, with Codex's words as its warning.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::session_control::StartingLevel;

use crate::config_read::permission_profiles::{
    CODEX_FULL_ACCESS_PROFILE, CODEX_WORKSPACE_PROFILE, CodexPermissionConfig,
    DEFAULT_PERMISSIONS_KEY, SANDBOX_MODE_KEY, selects_permission_profiles, walk_profile_chain,
};
use crate::config_read::{CodexConfigRead, read_codex_config, unreadable_config_reply};
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// The two keys a level is read from beside the sandbox's and the profiles'.
const APPROVAL_POLICY_KEY: &str = "approval_policy";
const APPROVALS_REVIEWER_KEY: &str = "approvals_reviewer";

// The effective values the level is read from.
#[derive(Deserialize)]
struct ConfigValues {
    sandbox_mode: Option<String>,
    // A string, or a granular table of the asks it lets through.
    approval_policy: Option<Value>,
    approvals_reviewer: Option<String>,
    #[serde(flatten)]
    permissions: CodexPermissionConfig,
}

/// The level and mode a new session in `working_folder` starts at, as Codex's own settings for
/// the folder set them on the started service `connection` reaches, one on the person's own Codex
/// folder; always in Build, since no setting starts Codex planning. Where Codex refuses the read,
/// Read-only with Codex's words as the warning, and with no warning where its refusal holds no
/// words. Fails as the read fails otherwise, an overloaded or draining service among them, and with
/// `CodexError::Transport` for a reply it cannot read.
pub(crate) async fn read_codex_starting_level(
    connection: &CodexAppServerConnection,
    working_folder: &Path,
) -> Result<StartingLevel, CodexError> {
    let read = match read_codex_config(connection, Some(working_folder), true).await {
        Ok(read) => read,
        Err(error) => {
            let Some(words) = error.provider_refusal_words() else {
                return Err(error);
            };
            return Ok(StartingLevel {
                level: PermissionLevel::Readonly,
                session_mode: SessionMode::Build,
                provider_warning: read_provider_words(words),
            });
        }
    };
    Ok(StartingLevel {
        level: compose_starting_level(&read)?,
        session_mode: SessionMode::Build,
        provider_warning: None,
    })
}

// The level the effective values give, or YOLO where no layer sets any of them, a key counting as
// set where `origins` names it or a leaf under it, since `origins` names only scalar leaves and a
// table such as a granular `approval_policy` shows as its leaves; a value no level matches gives
// the nearest more careful one. Fails as an unreadable reply where it lists no layers or the
// selected profile's chain meets a profile twice.
fn compose_starting_level(
    read: &CodexConfigRead<ConfigValues>,
) -> Result<PermissionLevel, CodexError> {
    let layers = read.layers.as_deref().ok_or_else(unreadable_config_reply)?;
    let is_set = |key: &str| {
        read.origins.keys().any(|origin| {
            origin
                .strip_prefix(key)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
    };
    if ![
        SANDBOX_MODE_KEY,
        DEFAULT_PERMISSIONS_KEY,
        APPROVAL_POLICY_KEY,
        APPROVALS_REVIEWER_KEY,
    ]
    .into_iter()
    .any(is_set)
    {
        return Ok(PermissionLevel::Yolo);
    }
    let values = &read.config;
    let Some(selected) = values
        .permissions
        .default_permissions
        .as_deref()
        .filter(|_| selects_permission_profiles(layers))
    else {
        return Ok(match values.sandbox_mode.as_deref() {
            Some("danger-full-access") => PermissionLevel::Yolo,
            Some("workspace-write") => compose_workspace_level(values),
            // Read-only, and a mode Codex added since, which no level is known to match.
            _ => PermissionLevel::Readonly,
        });
    };
    let chain = walk_profile_chain(selected, values.permissions.permissions.as_ref())?;
    Ok(match chain.built_in_root {
        Some(CODEX_FULL_ACCESS_PROFILE) => PermissionLevel::Yolo,
        Some(CODEX_WORKSPACE_PROFILE) => compose_workspace_level(values),
        // Read-only, and a profile with no built-in parent, whose sandbox no reply tells.
        _ => PermissionLevel::Readonly,
    })
}

// The level of a sandbox that writes inside the workspace, by when Codex asks and who reviews.
fn compose_workspace_level(values: &ConfigValues) -> PermissionLevel {
    match values.approval_policy.as_ref().and_then(Value::as_str) {
        Some("never") => PermissionLevel::Sandboxed,
        // `config/read` still reports `untrusted`, which Codex refuses when it loads a
        // conversation, so it starts at the most careful level.
        Some("untrusted") => PermissionLevel::Readonly,
        // On request, or a granular table of the asks it lets through.
        _ if values.approvals_reviewer.as_deref() == Some("auto_review") => {
            PermissionLevel::Reviewed
        }
        _ => PermissionLevel::Ask,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
    use sidekicks_contracts::wire::text::FreeFormText;

    use super::{ConfigValues, compose_starting_level, read_codex_starting_level};
    use crate::config_read::CodexConfigRead;
    use crate::transport::connection::scripted_service::scripted_connection;

    // The words Codex answers `config/read` with for a `config.toml` keeping the legacy `profile`
    // key, a `-32603` answer.
    const LEGACY_PROFILE_REFUSAL: &str = "failed to resolve feature override precedence: legacy \
        `profile = \"work\"` config is no longer supported; use `--profile work` with \
        `work.config.toml` instead";

    // A settings file Codex refuses starts the session Read-only in Build with Codex's whole
    // message as its warning, while an overloaded service still fails the read. Killed by the
    // refusal raised as the failure it was, by Codex's words dropped or cut, and by the branch
    // taking every error answer.
    #[rstest]
    #[case::codex_refuses_the_file(
        json!({"code": -32603, "message": LEGACY_PROFILE_REFUSAL}),
        true
    )]
    #[case::overloaded_service(
        json!({"code": -32001, "message": "Server overloaded; retry later."}),
        false
    )]
    #[tokio::test]
    async fn a_settings_file_codex_refuses_starts_the_session_read_only_with_codexs_words(
        #[case] answer: Value,
        #[case] is_refusal: bool,
    ) {
        let (connection, mut service, _frames) = scripted_connection();

        let reading = read_codex_starting_level(&connection, Path::new("/work/project"));
        let answered = async {
            let request = service.next_sent().await;
            assert_eq!(request["method"], "config/read", "{request}");
            service.send(&json!({"jsonrpc": "2.0", "id": request["id"], "error": answer}));
        };
        let (starting, ()) = tokio::join!(reading, answered);

        if is_refusal {
            let starting = starting.expect("Codex's refusal starts the session");
            assert_eq!(starting.level, PermissionLevel::Readonly);
            assert_eq!(starting.session_mode, SessionMode::Build);
            assert_eq!(
                starting.provider_warning.as_ref().map(FreeFormText::as_str),
                Some(LEGACY_PROFILE_REFUSAL)
            );
        } else {
            let error = starting.expect_err("an overloaded service fails the read");
            assert!(error.is_service_overloaded(), "{error}");
        }
    }

    // A person's own setting sets the level, as Codex starts on it: the built-in `:read-only` alone
    // is Read-only, a profile of theirs over `:workspace` that never asks is Sandboxed, and a
    // granular `approval_policy` alone, which Codex runs sandboxed, is Read-only. Killed by
    // `default_permissions` left out of the keys that count as set, by `default_permissions`
    // ignored, by a profile ranked by anything but its built-in parent, and by a key counted as set
    // only where `origins` names the key itself.
    #[rstest]
    #[case::built_in_read_only(
        json!({"default_permissions": ":read-only"}),
        json!({"default_permissions": ":read-only", "permissions": null}),
        &["default_permissions"],
        PermissionLevel::Readonly
    )]
    #[case::own_profile_over_workspace_that_never_asks(
        json!({
            "default_permissions": "mine",
            "approval_policy": "never",
            "permissions": {"mine": {"extends": ":workspace"}},
        }),
        json!({
            "default_permissions": "mine",
            "approval_policy": "never",
            "permissions": {"mine": {
                "description": null, "extends": ":workspace", "workspace_roots": null,
                "filesystem": null, "network": null, "credentials": null,
            }},
        }),
        &["default_permissions", "approval_policy", "permissions.mine.extends"],
        PermissionLevel::Sandboxed
    )]
    #[case::granular_approval_policy_alone(
        json!({"approval_policy": {"granular": {
            "sandbox_approval": true, "rules": true, "mcp_elicitations": false,
        }}}),
        json!({
            "default_permissions": null,
            "permissions": null,
            "approval_policy": {"granular": {
                "sandbox_approval": true, "rules": true, "skill_approval": false,
                "request_permissions": false, "mcp_elicitations": false,
            }},
        }),
        &[
            "approval_policy.granular.sandbox_approval",
            "approval_policy.granular.rules",
            "approval_policy.granular.mcp_elicitations",
        ],
        PermissionLevel::Readonly
    )]
    fn a_persons_codex_permission_default_sets_the_starting_level(
        #[case] user_layer: Value,
        #[case] effective: Value,
        #[case] user_keys: &[&str],
        #[case] level: PermissionLevel,
    ) {
        let user = json!({"type": "user", "file": "/home/person/.codex/config.toml"});
        let origins: serde_json::Map<String, Value> = user_keys
            .iter()
            .map(|key| {
                (
                    (*key).to_owned(),
                    json!({"name": user, "version": "sha256:user"}),
                )
            })
            .collect();
        // Codex's effective config names every key it declares, `null` where none is set.
        let mut config = effective;
        let members = config.as_object_mut().expect("the values are an object");
        for key in ["sandbox_mode", "approval_policy", "approvals_reviewer"] {
            members.entry(key).or_insert(Value::Null);
        }
        let reply: CodexConfigRead<ConfigValues> = serde_json::from_value(json!({
            "config": config,
            "origins": origins,
            "layers": [
                {"name": user, "version": "sha256:user", "config": user_layer},
                {"name": {"type": "system", "file": "/etc/codex/config.toml"},
                 "version": "sha256:system", "config": {}},
            ],
        }))
        .expect("the reply reads");

        assert_eq!(
            compose_starting_level(&reply).expect("the level composes"),
            level
        );
    }
}
