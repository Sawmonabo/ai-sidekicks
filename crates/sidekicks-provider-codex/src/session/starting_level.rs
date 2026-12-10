//! The level a new Codex session starts at, read from the person's own Codex settings for the
//! session's folder on a service on the person's own Codex folder: `config/read` with the folder as
//! `cwd`, which names the layer that set each key, and, where a layer sets the level, the posture
//! Codex gives a throwaway conversation on those settings, so Codex resolves its own layers, the
//! project's under the person's own trust, and which profile they select. Where Codex reports a
//! profile active, the level is that of the built-in profile it resolves to through each
//! `extends`; otherwise it is that of the sandbox the conversation runs in. With none of
//! `sandbox_mode`, `default_permissions`, `approval_policy` and `approvals_reviewer` set by a layer
//! the session starts at YOLO. Where Codex refuses the read or the conversation, the session starts
//! Read-only, the most careful level, with Codex's words as its warning.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::session_control::StartingLevel;

use crate::config_read::permission_profiles::{
    CODEX_FULL_ACCESS_PROFILE, CODEX_WORKSPACE_PROFILE, CodexPermissionConfig,
    DEFAULT_PERMISSIONS_KEY, SANDBOX_MODE_KEY, walk_profile_chain,
};
use crate::config_read::{CodexConfigRead, read_codex_config};
use crate::lifecycle::naming::lockdown::read_config_server_names;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::permission_profiles::{CodexSettingsPosture, read_codex_settings_posture};

/// The two keys a level is read from beside the sandbox's and the profiles'.
const APPROVAL_POLICY_KEY: &str = "approval_policy";
const APPROVALS_REVIEWER_KEY: &str = "approvals_reviewer";

/// The sandboxes a conversation on Codex's older keys runs in, as its start names them.
const FULL_ACCESS_SANDBOX_TYPE: &str = "dangerFullAccess";
const WORKSPACE_WRITE_SANDBOX_TYPE: &str = "workspaceWrite";

// The effective values the level is read from, and the rest of the config, whose tool servers the
// throwaway conversation switches off.
#[derive(Deserialize)]
struct ConfigValues {
    // A string, or a granular table of the asks it lets through.
    approval_policy: Option<Value>,
    approvals_reviewer: Option<String>,
    #[serde(flatten)]
    permissions: CodexPermissionConfig,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

/// The level and mode a new session in `working_folder` starts at, as Codex's own settings for
/// the folder set them on `service`, a started one on the person's own Codex folder that may hold
/// a throwaway conversation of its own; always in Build, since no setting starts Codex planning.
/// Where Codex refuses the read or the conversation, Read-only with Codex's words as the warning,
/// and with no warning where its refusal holds no words. Fails as the read or the conversation
/// fails otherwise, an overloaded or draining service among them, and with `CodexError::Transport`
/// for a reply it cannot read.
pub(crate) async fn read_codex_starting_level(
    service: &CodexService,
    working_folder: &Path,
) -> Result<StartingLevel, CodexError> {
    let connection = service.connection()?;
    let read = match read_codex_config(&connection, Some(working_folder), false).await {
        Ok(read) => read,
        Err(error) => return settle_refusal(error),
    };
    if !is_level_set(&read) {
        return Ok(compose_build_level(PermissionLevel::Yolo));
    }
    let server_names = read_config_server_names(&read.config.rest);
    let posture =
        match read_codex_settings_posture(service, Some(working_folder), &server_names).await {
            Ok(posture) => posture,
            Err(error) => return settle_refusal(error),
        };
    Ok(compose_build_level(compose_starting_level(
        &read.config,
        &posture,
    )?))
}

// Read-only with Codex's words where `error` is Codex's refusal of the settings; `error` itself
// otherwise.
fn settle_refusal(error: CodexError) -> Result<StartingLevel, CodexError> {
    let Some(words) = error.provider_refusal_words() else {
        return Err(error);
    };
    Ok(StartingLevel {
        level: PermissionLevel::Readonly,
        session_mode: SessionMode::Build,
        provider_warning: read_provider_words(words),
    })
}

fn compose_build_level(level: PermissionLevel) -> StartingLevel {
    StartingLevel {
        level,
        session_mode: SessionMode::Build,
        provider_warning: None,
    }
}

// Whether a layer sets any key a level is read from, a key counting as set where `origins` names
// it or a leaf under it, since `origins` names only scalar leaves and a table such as a granular
// `approval_policy` shows as its leaves.
fn is_level_set(read: &CodexConfigRead<ConfigValues>) -> bool {
    let is_set = |key: &str| {
        read.origins.keys().any(|origin| {
            origin
                .strip_prefix(key)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
    };
    [
        SANDBOX_MODE_KEY,
        DEFAULT_PERMISSIONS_KEY,
        APPROVAL_POLICY_KEY,
        APPROVALS_REVIEWER_KEY,
    ]
    .into_iter()
    .any(is_set)
}

// The level `posture` gives under the effective `values`: the built-in root of the profile Codex
// reports active, else the sandbox its conversation runs in; a profile or sandbox no level matches
// gives the nearest more careful one. Fails as an unreadable reply where the active profile's
// chain meets a profile twice.
fn compose_starting_level(
    values: &ConfigValues,
    posture: &CodexSettingsPosture,
) -> Result<PermissionLevel, CodexError> {
    let Some(active) = posture.profile.as_deref() else {
        return Ok(match posture.sandbox_type.as_deref() {
            Some(FULL_ACCESS_SANDBOX_TYPE) => PermissionLevel::Yolo,
            Some(WORKSPACE_WRITE_SANDBOX_TYPE) => compose_workspace_level(values),
            // Read-only, and a sandbox Codex added since, which no level is known to match.
            _ => PermissionLevel::Readonly,
        });
    };
    let chain = walk_profile_chain(active, values.permissions.permissions.as_ref())?;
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

    use super::{ConfigValues, compose_starting_level, is_level_set, settle_refusal};
    use crate::config_read::{CodexConfigRead, read_codex_config};
    use crate::thread::permission_profiles::CodexSettingsPosture;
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

        let reading =
            read_codex_config::<ConfigValues>(&connection, Some(Path::new("/work/project")), false);
        let answered = async {
            let request = service.next_sent().await;
            assert_eq!(request["method"], "config/read", "{request}");
            service.send(&json!({"jsonrpc": "2.0", "id": request["id"], "error": answer}));
        };
        let (read, ()) = tokio::join!(reading, answered);
        let starting = settle_refusal(read.err().expect("Codex answers the read with an error"));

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

    // A person's own setting sets the level, as Codex starts a conversation on it: the built-in
    // `:read-only` is Read-only, a profile of theirs over `:workspace` that never asks is
    // Sandboxed, and a granular `approval_policy` on Codex's older keys is the level of the sandbox
    // Codex runs it in. Killed by `default_permissions` left out of the keys that count as set, by
    // the profile Codex reports ignored, by a profile ranked by anything but its built-in parent,
    // by the sandbox Codex runs ignored, and by a key counted as set only where `origins` names
    // the key itself.
    #[rstest]
    #[case::built_in_read_only(
        json!({"default_permissions": ":read-only", "permissions": null}),
        &["default_permissions"],
        (Some(":read-only"), "readOnly"),
        PermissionLevel::Readonly
    )]
    #[case::own_profile_over_workspace_that_never_asks(
        json!({
            "default_permissions": "mine",
            "approval_policy": "never",
            "permissions": {"mine": {
                "description": null, "extends": ":workspace", "workspace_roots": null,
                "filesystem": null, "network": null, "credentials": null,
            }},
        }),
        &["default_permissions", "approval_policy", "permissions.mine.extends"],
        (Some("mine"), "workspaceWrite"),
        PermissionLevel::Sandboxed
    )]
    #[case::granular_approval_policy_read_only(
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
        (None, "readOnly"),
        PermissionLevel::Readonly
    )]
    fn a_persons_codex_permission_default_sets_the_starting_level(
        #[case] effective: Value,
        #[case] user_keys: &[&str],
        #[case] posture: (Option<&str>, &str),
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
        }))
        .expect("the reply reads");
        let (profile, sandbox_type) = posture;
        let posture = CodexSettingsPosture {
            profile: profile.map(str::to_owned),
            sandbox_type: Some(sandbox_type.to_owned()),
        };

        assert!(is_level_set(&reply));
        assert_eq!(
            compose_starting_level(&reply.config, &posture).expect("the level composes"),
            level
        );
    }
}
