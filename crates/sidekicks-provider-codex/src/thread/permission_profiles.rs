//! The permission profile a Codex thread runs under, as the daemon asked for it and as Codex
//! reports it on `thread/settings/updated`. A report naming a profile the daemon never asked the
//! thread for, or none, is a drift: something other than the daemon moved the conversation's
//! posture. The actor fences the next turn until the current settings are restored.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::session::controls::methods::PermissionLevel;

use crate::config_read::permission_profiles::{
    CODEX_FULL_ACCESS_PROFILE, CODEX_READ_ONLY_PROFILE, CODEX_WORKSPACE_PROFILE,
    CodexPermissionProfile, walk_profile_chain,
};
use crate::permission_level::{
    compose_codex_approval_policy, compose_codex_approvals_reviewer, compose_codex_profile_name,
};
use crate::session::errors::CodexError;
use crate::thread::settings::CodexThreadSettings;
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
    thread_settings: Option<CodexReportedSettings>,
}

/// The permission profile and approval rules reported for the same conversation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexReportedSettings {
    active_permission_profile: Option<Box<RawValue>>,
    /// When the provider permits asking.
    pub(crate) approval_policy: Option<Value>,
    /// Who can approve.
    pub(crate) approvals_reviewer: Option<String>,
}

impl CodexReportedSettings {
    /// A matching filesystem profile alone does not confirm the approval rules.
    pub(crate) fn matches_approval(&self, level: PermissionLevel) -> bool {
        self.approval_policy
            .as_ref()
            .is_none_or(|policy| *policy == serde_json::json!(compose_codex_approval_policy(level)))
            && match self.approvals_reviewer.as_deref() {
                None => level != PermissionLevel::Reviewed,
                Some(reviewer) => {
                    serde_json::json!(compose_codex_approvals_reviewer(level)) == reviewer
                }
            }
    }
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

/// A settings frame can change one of the profile, approval policy or reviewer
/// independently. Leave repair to the actor, using the current level when it acts.
pub(crate) fn has_permission_drift(
    profiles: &mut CodexThreadPermissionProfiles,
    thread_id: &str,
    level: PermissionLevel,
    settings: &CodexThreadSettings,
    params: &RawValue,
) -> bool {
    let Some(updated) = read_codex_object::<ThreadSettingsUpdatedParams>(params.get()) else {
        return false;
    };
    if updated.thread_id.as_deref() != Some(thread_id) {
        return false;
    }
    let Some(members) = updated.thread_settings else {
        return true;
    };
    let active = members
        .active_permission_profile
        .as_deref()
        .and_then(read_active_permission_profile)
        .unwrap_or_else(|| "none".to_owned());
    let changed = profiles.read_drift(active.clone()).is_some();
    if !changed && members.matches_approval(level) {
        return false;
    }
    CodexTransportDiagnostic::PermissionProfileDrifted {
        thread_id: thread_id.to_owned(),
        active_profile: active,
        expected_profile: compose_codex_profile_name(level, &settings.profile_folders),
    }
    .report();
    true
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
