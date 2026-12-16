//! The permission profile a Codex thread runs under, as the daemon asked for it and as Codex
//! reports it on `thread/settings/updated`. A report naming a profile the daemon never asked the
//! thread for, or none, is a drift: something other than the daemon moved the conversation's
//! posture. The daemon reports the change and asks for its own profile again.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::session::controls::methods::PermissionLevel;

use crate::app_server_protocol::THREAD_SETTINGS_UPDATE_METHOD;
use crate::config_read::permission_profiles::{
    CODEX_FULL_ACCESS_PROFILE, CODEX_READ_ONLY_PROFILE, CODEX_WORKSPACE_PROFILE,
    CodexPermissionProfile, walk_profile_chain,
};
use crate::permission_level::{compose_codex_level_settings, compose_codex_profile_name};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::settings::{CodexThreadSettings, CodexThreadSettingsUpdateParams};
use crate::thread::view::read_active_permission_profile;
use crate::transport::connection::read_codex_object;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// The sandboxes a conversation on Codex's older keys runs in, as its start names them.
const FULL_ACCESS_SANDBOX_TYPE: &str = "dangerFullAccess";
const WORKSPACE_WRITE_SANDBOX_TYPE: &str = "workspaceWrite";

/// The profile Codex last reported for a thread, and the ones asked for since, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexThreadPermissionProfiles {
    /// The profile Codex last confirmed.
    confirmed: String,
    /// The profiles asked for since, oldest first.
    pending: Vec<String>,
}

/// The permission profile or sandbox of a conversation, from its settings or its start reply.
pub(crate) struct CodexSettingsPosture<'settings> {
    /// The permission profile Codex reports active, the settings' named one or its implicit
    /// built-in; `None` where the conversation runs Codex's older sandbox keys.
    pub(crate) profile: Option<&'settings str>,
    /// The sandbox mode in the settings or sandbox type in a conversation reply.
    pub(crate) sandbox_type: Option<&'settings str>,
}

/// The members of `thread/settings/updated` the check reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadSettingsUpdatedParams {
    thread_id: Option<String>,
    thread_settings: Option<ThreadSettingsMembers>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadSettingsMembers {
    active_permission_profile: Option<Box<RawValue>>,
}

impl CodexSettingsPosture<'_> {
    /// The level this posture runs at under `profiles`, the person's permission profiles, with
    /// `approval_policy` deciding when Codex asks and `approvals_reviewer` who reviews: from the
    /// built-in root of the profile Codex reports active, else from the sandbox its conversation
    /// runs in; a profile or sandbox no level matches gives the nearest more careful one. Fails as
    /// an unreadable reply where the active profile's chain meets a profile twice.
    pub(crate) fn level(
        &self,
        profiles: Option<&BTreeMap<String, CodexPermissionProfile>>,
        approval_policy: Option<&Value>,
        approvals_reviewer: Option<&str>,
    ) -> Result<PermissionLevel, CodexError> {
        let workspace_level = || compose_workspace_level(approval_policy, approvals_reviewer);
        let Some(active) = self.profile else {
            return Ok(match self.sandbox_type {
                Some(FULL_ACCESS_SANDBOX_TYPE | "danger-full-access") => PermissionLevel::Yolo,
                Some(WORKSPACE_WRITE_SANDBOX_TYPE | "workspace-write") => workspace_level(),
                // Read-only, and a sandbox Codex added since, which no level is known to match.
                _ => PermissionLevel::Readonly,
            });
        };
        Ok(match walk_profile_chain(active, profiles)?.built_in_root {
            Some(CODEX_FULL_ACCESS_PROFILE) => PermissionLevel::Yolo,
            Some(CODEX_WORKSPACE_PROFILE) => workspace_level(),
            Some(CODEX_READ_ONLY_PROFILE) => PermissionLevel::Readonly,
            // A loaded conversation can name a private profile absent from the settings read.
            // Only a conversation reply reports the actual sandbox in that case.
            _ => match self.sandbox_type {
                Some(FULL_ACCESS_SANDBOX_TYPE) => PermissionLevel::Yolo,
                Some(WORKSPACE_WRITE_SANDBOX_TYPE) => workspace_level(),
                _ => PermissionLevel::Readonly,
            },
        })
    }
}

impl CodexThreadPermissionProfiles {
    /// The profiles of a thread just established: its reply ran the level's profile.
    pub(crate) fn established(settings: &CodexThreadSettings) -> Self {
        Self::running(compose_codex_profile_name(
            settings.level,
            &settings.profile_folders,
        ))
    }

    /// The profiles of a thread whose reply ran `profile`, `none` where it named none.
    pub(crate) fn running(profile: String) -> Self {
        Self {
            confirmed: profile,
            pending: Vec::new(),
        }
    }

    /// Records a profile about to be asked for, before its request is sent, once per change.
    pub(crate) fn note_asked(&mut self, profile: &str) {
        let newest = self.pending.last().unwrap_or(&self.confirmed);
        if newest != profile {
            self.pending.push(profile.to_owned());
        }
    }

    /// Reads one report of the thread's active profile, `"none"` when it names none: `None` when
    /// the daemon asked for it, the profiles moving on to it, else the drifted profile.
    pub(crate) fn read_drift(&mut self, active_profile: String) -> Option<String> {
        if active_profile == self.confirmed {
            return None;
        }
        let Some(asked_at) = self
            .pending
            .iter()
            .position(|asked| *asked == active_profile)
        else {
            return Some(active_profile);
        };
        self.pending.drain(..=asked_at);
        self.confirmed = active_profile;
        None
    }
}

/// Checks the profile a `thread/settings/updated` for the thread `thread_id` reports, and when the
/// daemon never asked for it reports the drift and asks Codex for the session's own posture
/// again, which holds from the next turn. A failed ask is reported, the drift standing until the
/// next turn names its posture.
pub(crate) fn correct_codex_permission_profile_drift(
    profiles: &mut CodexThreadPermissionProfiles,
    service: &Arc<CodexService>,
    thread_id: &str,
    settings: &CodexThreadSettings,
    params: &RawValue,
) {
    let Some(updated) = read_codex_object::<ThreadSettingsUpdatedParams>(params.get()) else {
        return;
    };
    if updated.thread_id.as_deref() != Some(thread_id) {
        return;
    }
    let active_profile = updated
        .thread_settings
        .and_then(|members| members.active_permission_profile)
        .and_then(|profile| read_active_permission_profile(&profile))
        .unwrap_or_else(|| "none".to_owned());
    let Some(active_profile) = profiles.read_drift(active_profile) else {
        return;
    };
    let posture = compose_codex_level_settings(settings.level, &settings.profile_folders);
    CodexTransportDiagnostic::PermissionProfileDrifted {
        thread_id: thread_id.to_owned(),
        active_profile,
        expected_profile: posture.permissions.clone(),
    }
    .report();
    profiles.note_asked(&posture.permissions);
    let params = CodexThreadSettingsUpdateParams {
        thread_id: thread_id.to_owned(),
        collaboration_mode: None,
        permissions: Some(posture.permissions),
        approval_policy: Some(posture.approval_policy.into()),
        approvals_reviewer: Some(posture.approvals_reviewer.into()),
        service_tier: None,
    };
    let service = Arc::clone(service);
    let thread_id = thread_id.to_owned();
    tokio::spawn(async move {
        let restored = match service.connection() {
            Ok(connection) => connection
                .request(THREAD_SETTINGS_UPDATE_METHOD, &params)
                .await
                .map(drop),
            Err(error) => Err(error),
        };
        if let Err(error) = restored {
            CodexTransportDiagnostic::PermissionProfileRestoreFailed {
                thread_id,
                error: Box::new(error),
            }
            .report();
        }
    });
}

// The level of a sandbox that writes inside the workspace, by when Codex asks and who reviews.
fn compose_workspace_level(
    approval_policy: Option<&Value>,
    approvals_reviewer: Option<&str>,
) -> PermissionLevel {
    match approval_policy.and_then(Value::as_str) {
        Some("never") => PermissionLevel::Sandboxed,
        // On request, or a granular table of the asks it lets through.
        _ if approvals_reviewer == Some("auto_review") => PermissionLevel::Reviewed,
        _ => PermissionLevel::Ask,
    }
}
