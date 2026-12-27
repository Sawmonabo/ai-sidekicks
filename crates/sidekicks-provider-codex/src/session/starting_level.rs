//! A new session requests the level in the person's own settings, or YOLO if unset.
//! Codex's profile catalog and approval requirements on the target account constrain the choice.
//! The real conversation reports any substitution of its own newly generated profile.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::session_control::{
    StartingLevel, StartingLevelParams, permission_level_not_offered,
};
use sidekicks_provider::wsl::GuestHome;
use strum::VariantArray;

use crate::app_server_protocol::{PERMISSION_PROFILE_LIST_METHOD, PermissionProfileListParams};
use crate::compaction::bound::CodexWindowConfig;
use crate::config_read::permission_profiles::{
    CODEX_FULL_ACCESS_PROFILE, CodexPermissionConfig, CodexPermissionRequirements,
    DEFAULT_PERMISSIONS_KEY, SANDBOX_MODE_KEY, selection_layer,
};
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigRead, read_codex_config, read_codex_requirements,
    unreadable_config_reply,
};
use crate::permission_level::{
    CodexProfileBase, codex_profile_base, compose_codex_approval_policy,
    compose_codex_approvals_reviewer,
};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::session::errors::CodexError;
use crate::thread::permission_profiles::CodexSettingsPosture;
use crate::transport::connection::{
    CodexAppServerConnection, CodexPageCursors, read_codex_object, unreadable_reply,
};

/// The person's own settings for a draft or new session, from one layered read.
#[derive(Deserialize)]
pub(crate) struct CodexSessionConfig {
    /// Model selected in the settings.
    pub(crate) model: Option<ProviderToken>,
    /// Effort selected in the settings.
    pub(crate) model_reasoning_effort: Option<ProviderToken>,
    /// Window and compaction settings Codex resolves for the folder.
    #[serde(flatten)]
    pub(crate) window: CodexWindowConfig,
    /// Memory controls from this same layered configuration.
    #[serde(flatten)]
    pub(super) memory: super::memory::CodexMemorySwitchConfig,
    /// The permission settings from the same read.
    #[serde(flatten)]
    pub(crate) permissions: CodexPermissionConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProfilePage {
    data: Vec<Profile>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Profile {
    id: String,
    allowed: bool,
}

/// The personal settings for this folder, or for a chat with no project. Fails as the service
/// startup or the config read fails.
pub(crate) async fn read_codex_session_config(
    registry: &CodexServiceRegistry,
    guest: Option<&Arc<GuestHome>>,
    folder: Option<&Path>,
) -> Result<CodexConfigRead<CodexSessionConfig>, CodexError> {
    registry
        .read_on_personal_folder(guest, PersonalFolderRead::Config, |service| async move {
            let connection = service.connection()?;
            read_codex_config(&connection, folder, true).await
        })
        .await
}

/// The requested starting level in Build, limited to the nearest more careful allowed level.
/// An ordinary draft can start at Read-only with Codex's warning. A hand-off
/// needs a confirmed level, so any failed read reaches its caller.
pub(crate) async fn read_codex_starting_level(
    registry: &CodexServiceRegistry,
    params: StartingLevelParams,
) -> Result<StartingLevel, CodexError> {
    let guest = registry
        .session_guest(params.session_id, &params.provider_account_id)
        .await
        .map_err(CodexError::Driver)?;
    let folder = Some(params.working_folder.as_path());
    let requested = match read_codex_session_config(registry, guest.as_ref(), folder).await {
        Ok(read) => params
            .requested_level
            .unwrap_or(compose_starting_level(&read)?),
        Err(error) if params.require_exact => return Err(error),
        Err(error) => {
            let mut refused = settle_refusal(error)?;
            refused.requested_level = params.requested_level.unwrap_or(refused.level);
            return Ok(refused);
        }
    };
    let account = &params.provider_account_id;
    let level = registry
        .read_on_account_home(account, guest.as_ref(), |service| async move {
            let connection = service.connection()?;
            let _hold = service.hold_payer(account, &connection)?;
            let allowed =
                read_allowed_levels(&connection, folder, Some(params.model.as_str()), None).await?;
            let sandbox_ready = if StartingLevel::nearest_available(requested, &allowed, true)
                == PermissionLevel::Sandboxed
            {
                let sandbox = service.sandbox_readiness(account).await;
                if params.require_exact && requested == PermissionLevel::Sandboxed {
                    sandbox
                        .check()
                        .map_err(|error| CodexError::Driver(error.into()))?;
                }
                sandbox.is_selectable()
            } else {
                false
            };
            StartingLevel::confirmed_level(requested, &allowed, sandbox_ready)
                .ok_or_else(|| CodexError::Driver(permission_level_not_offered(requested).into()))
        })
        .await;
    match level {
        Ok(level) => Ok(StartingLevel {
            requested_level: requested,
            level,
            session_mode: SessionMode::Build,
            provider_warning: None,
        }),
        Err(error) if params.require_exact => Err(error),
        Err(error) => Ok(StartingLevel {
            requested_level: requested,
            ..settle_refusal(error)?
        }),
    }
}

/// The levels in menu order for this account and folder. Codex checks the built-ins against
/// sandbox and filesystem requirements. Fails if either policy or catalog read fails.
pub(crate) async fn read_allowed_levels(
    connection: &CodexAppServerConnection,
    folder: Option<&Path>,
    model: Option<&str>,
    thread: Option<&str>,
) -> Result<Vec<PermissionLevel>, CodexError> {
    let requirements = read_codex_requirements::<CodexPermissionRequirements>(connection)
        .await?
        .unwrap_or_default();
    let required = model.is_some_and(|name| requirements.requires_review(name));
    let mut cursors = CodexPageCursors::default();
    let mut cursor = None;
    // Keep the fixed set of levels rather than the whole catalog of custom profiles.
    let mut candidates = PermissionLevel::VARIANTS
        .iter()
        .copied()
        .filter(|&level| !required || level == PermissionLevel::Reviewed)
        .filter(|&level| {
            requirements
                .allowed_approval_policies
                .as_ref()
                .is_none_or(|policies| {
                    policies.contains(&json!(compose_codex_approval_policy(level)))
                })
                && requirements
                    .allowed_approvals_reviewers
                    .as_ref()
                    .is_none_or(|reviewers| {
                        reviewers.contains(&json!(compose_codex_approvals_reviewer(level)))
                    })
        })
        .map(|level| {
            let base = codex_profile_base(level)
                .map_or(CODEX_FULL_ACCESS_PROFILE, CodexProfileBase::as_str);
            (level, base, false)
        })
        .collect::<Vec<_>>();
    loop {
        let reply = connection
            .request(
                PERMISSION_PROFILE_LIST_METHOD,
                &PermissionProfileListParams {
                    cursor,
                    limit: None,
                    cwd: folder.map(|folder| folder.to_string_lossy().into_owned()),
                },
            )
            .await?;
        let page = read_codex_object::<ProfilePage>(reply.get())
            .ok_or_else(|| unreadable_reply(PERMISSION_PROFILE_LIST_METHOD))?;
        for (_, base, allowed) in &mut candidates {
            *allowed |= page
                .data
                .iter()
                .any(|profile| profile.allowed && profile.id == *base);
        }
        cursor = cursors.next(PERMISSION_PROFILE_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            break;
        }
    }
    let mut allowed = candidates
        .into_iter()
        .filter_map(|(level, _, allowed)| allowed.then_some(level))
        .collect::<Vec<_>>();
    // Codex can turn off its reviewer even when managed policy names no restriction.
    // A missing reading cannot authorize Auto, but still leaves manual choices usable.
    if allowed.contains(&PermissionLevel::Reviewed)
        && !matches!(
            crate::config_read::read_feature_switch(
                connection,
                thread.map(str::to_owned),
                "guardian_approval",
            )
            .await,
            Ok(Some(true))
        )
    {
        allowed.retain(|level| *level != PermissionLevel::Reviewed);
    }
    Ok(allowed)
}

/// Read-only with Codex's words where `error` is Codex's refusal of the settings; `error` itself
/// otherwise.
pub(crate) fn settle_refusal(error: CodexError) -> Result<StartingLevel, CodexError> {
    let Some(words) = error.provider_refusal_words() else {
        return Err(error);
    };
    Ok(StartingLevel {
        requested_level: PermissionLevel::Readonly,
        level: PermissionLevel::Readonly,
        session_mode: SessionMode::Build,
        provider_warning: read_provider_words(words),
    })
}

/// The level in the person's explicit settings, or YOLO if unset. Fails for an unreadable
/// profile chain or missing layers.
pub(crate) fn compose_starting_level(
    read: &CodexConfigRead<CodexSessionConfig>,
) -> Result<PermissionLevel, CodexError> {
    // Only the person's home and projects it trusts can choose the requested level.
    // Requirements on the target account constrain it separately.
    let layers = read.layers.as_deref().ok_or_else(unreadable_config_reply)?;
    let personal = layers.iter().filter(|layer| {
        layer.disabled_reason.is_none()
            && matches!(
                layer.name.kind.as_str(),
                CodexConfigLayerSource::USER_KIND | CodexConfigLayerSource::PROJECT_KIND
            )
    });
    let selection = selection_layer(personal.clone());
    let setting = |key: &str| {
        personal
            .clone()
            .find_map(|layer| layer.config.get(key).filter(|value| !value.is_null()))
    };
    let approval = setting("approval_policy");
    let reviewer = setting("approvals_reviewer").and_then(serde_json::Value::as_str);
    if selection.is_none() && approval.is_none() && reviewer.is_none() {
        return Ok(PermissionLevel::Yolo);
    }
    let posture = CodexSettingsPosture {
        profile: selection.and_then(|layer| layer.config[DEFAULT_PERMISSIONS_KEY].as_str()),
        sandbox_type: selection.and_then(|layer| layer.config[SANDBOX_MODE_KEY].as_str()),
    };
    posture.level(
        read.config.permissions.permissions.as_ref(),
        approval,
        reviewer,
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
    use sidekicks_contracts::wire::text::FreeFormText;
    use sidekicks_provider::driver::session_control::StartingLevel;

    use super::{CodexSessionConfig, compose_starting_level, read_allowed_levels, settle_refusal};
    use crate::config_read::{CodexConfigRead, read_codex_config};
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

        let reading = read_codex_config::<CodexSessionConfig>(
            &connection,
            Some(Path::new("/work/project")),
            true,
        );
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

    // The requested level follows the person's settings. The target account permits asking
    // in a workspace but neither full access, no-ask execution nor automatic review.
    #[rstest]
    #[case::built_in_read_only(
        json!({"default_permissions": ":read-only", "permissions": null}),
        &["default_permissions"],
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
        PermissionLevel::Readonly
    )]
    #[tokio::test]
    async fn a_persons_codex_permission_default_sets_the_starting_level(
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
        let mut layer = effective.clone();
        layer["sandbox_workspace_write"] = json!({"writable_roots": ["/home/person/notes"]});
        let mut config = effective;
        config["sandbox_workspace_write"] = json!({"writable_roots": ["/from-project"]});
        let members = config.as_object_mut().expect("the values are an object");
        for key in ["sandbox_mode", "approval_policy", "approvals_reviewer"] {
            members.entry(key).or_insert(Value::Null);
        }
        let reply: CodexConfigRead<CodexSessionConfig> = serde_json::from_value(json!({
            "config": config,
            "origins": origins,
            "layers": [
                {"name": {"type": "project", "dotCodexFolder": "/work/project/.codex"},
                 "config": {"sandbox_mode": "danger-full-access"},
                 "version": "sha256:project", "disabledReason": "Untrusted"},
                {"name": {"type": "project", "dotCodexFolder": "/work/.codex"},
                 "config": {"sandbox_workspace_write": {"writable_roots": ["/from-project"]}},
                 "version": "sha256:outer-project"},
                {"name": user, "version": "sha256:user", "config": layer},
            ],
        }))
        .expect("the reply reads");
        let folders = reply
            .personal_writable_roots()
            .expect("the extra folders read");
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].as_str(), "/home/person/notes");
        let requested = compose_starting_level(&reply).expect("the level composes");
        assert_eq!(requested, level);

        let (connection, mut service, _frames) = scripted_connection();
        let reading =
            read_allowed_levels(&connection, Some(Path::new("/work/project")), None, None);
        let answered = async {
            let requirements = service.next_sent().await;
            assert_eq!(requirements["method"], "configRequirements/read");
            service.answer(
                &requirements,
                &json!({"requirements": {
                    "allowedApprovalPolicies": ["on-request"],
                    "allowedApprovalsReviewers": ["user"],
                    "defaultPermissions": ":read-only",
                    "allowedPermissionProfiles": {":workspace": true, ":read-only": true},
                }}),
            );
            let profiles = service.next_sent().await;
            assert_eq!(profiles["method"], "permissionProfile/list");
            assert_eq!(profiles["params"]["cwd"], "/work/project");
            service.answer(
                &profiles,
                &json!({"data": [
                {"id": ":read-only", "allowed": true},
                {"id": ":danger-full-access", "allowed": false},
            ], "nextCursor": "workspace"}),
            );
            let workspace = service.next_sent().await;
            assert_eq!(workspace["params"]["cursor"], "workspace");
            service.answer(
                &workspace,
                &json!({"data": [
                {"id": ":workspace", "allowed": true},
            ], "nextCursor": null}),
            );
        };
        let (allowed, ()) = tokio::join!(reading, answered);
        let expected = if level == PermissionLevel::Readonly {
            PermissionLevel::Readonly
        } else {
            PermissionLevel::Ask
        };
        let allowed = allowed.expect("Codex lists the allowed levels");
        assert_eq!(
            StartingLevel::nearest_allowed(requested, |level| allowed.contains(&level)),
            expected
        );
    }
}
