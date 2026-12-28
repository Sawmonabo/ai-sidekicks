//! The level Codex runs a session's conversation at where it fell back from the permission profile
//! the session's level asked for to the default its managed requirements set, as Codex does for a
//! profile they do not allow: read from the start, resume or fork reply, held on the record as the
//! level Codex reports and handed to the daemon's follow, which stores it as the session's level,
//! so the session never shows a level its conversation does not run at. Codex's own warning of the
//! fallback, which only a start sends, reaches the session as its other settings warnings do.

use std::error::Error;
use std::sync::Arc;

use serde_json::value::RawValue;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::session_control::permission_level_not_offered;

use crate::config_read::permission_profiles::CodexPermissionConfig;
use crate::config_read::read_codex_config;
use crate::lifecycle::CodexDriverParts;
use crate::permission_level::compose_codex_profile_name;
use crate::session::errors::CodexError;
use crate::session::state::{CodexSessionRecord, LevelFallback};
use crate::thread::permission_profiles::{
    CodexReportedSettings, CodexSettingsPosture, CodexThreadPermissionProfiles,
};
use crate::thread::settings::CodexThreadSettings;
use crate::thread::view::{read_thread_permission_profile, read_thread_sandbox_type};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

/// The profile Codex runs a conversation under in place of the one its level asked for.
pub(crate) struct CodexProfileFallback {
    /// The profile Codex reports active, `none` where it reports none.
    pub(crate) profile: String,
    /// The level that profile runs at, `None` where it is the level the session holds.
    pub(crate) level: Option<PermissionLevel>,
}

/// A loaded conversation may have ignored the resume overrides entirely.
/// Observe its actual profile, but never feed stale access into the resumed mode.
pub(crate) fn loaded_profile_fallback(
    reply: &RawValue,
    settings: &CodexThreadSettings,
) -> Option<CodexProfileFallback> {
    let profile = read_thread_permission_profile(reply);
    let approvals = read_codex_object::<CodexReportedSettings>(reply.get());
    if profile.as_deref()
        == Some(compose_codex_profile_name(settings.level, &settings.profile_folders).as_str())
        && approvals.is_some_and(|report| report.matches_approval(settings.level))
    {
        return None;
    }
    Some(CodexProfileFallback {
        profile: profile.unwrap_or_else(|| "none".to_owned()),
        level: None,
    })
}

/// Reads whether the start, resume or fork reply `reply` runs its conversation under the profile
/// `settings`' level asks for; where it runs another, the level that one runs at, read as a new
/// session's starting level reads a posture, with the person's profiles read on `connection` at
/// the session's folder and the asks the reply names. `None` where Codex runs the profile asked
/// for. Fails as that read fails, and as an unreadable reply where the profile's chain meets a
/// profile twice.
pub(crate) async fn read_codex_profile_fallback(
    connection: &CodexAppServerConnection,
    reply: &RawValue,
    settings: &CodexThreadSettings,
) -> Result<Option<CodexProfileFallback>, CodexError> {
    let profile = read_thread_permission_profile(reply);
    let asked = compose_codex_profile_name(settings.level, &settings.profile_folders);
    let approvals = read_codex_object::<CodexReportedSettings>(reply.get());
    let auto = approvals
        .as_ref()
        .and_then(|reply| reply.approvals_reviewer.as_deref())
        == Some("auto_review");
    if auto && settings.level != PermissionLevel::Reviewed {
        return Err(CodexError::Driver(
            permission_level_not_offered(settings.level).into(),
        ));
    }
    if profile.as_deref() == Some(asked.as_str()) {
        let matches = |level| {
            approvals
                .as_ref()
                .is_some_and(|report| report.matches_approval(level))
        };
        if matches(settings.level) {
            return Ok(None);
        }
        // Automatic review may be withdrawn on the same workspace profile.
        // A managed no-asks policy cannot grant a more permissive fallback.
        if matches!(
            settings.level,
            PermissionLevel::Reviewed | PermissionLevel::Sandboxed
        ) && matches(PermissionLevel::Ask)
        {
            return Ok(Some(CodexProfileFallback {
                profile: asked,
                level: Some(PermissionLevel::Ask),
            }));
        }
        return Err(CodexError::Driver(
            permission_level_not_offered(settings.level).into(),
        ));
    }
    let sandbox_type = read_thread_sandbox_type(reply);
    let posture = CodexSettingsPosture {
        profile: profile.as_deref(),
        sandbox_type: sandbox_type.as_deref(),
    };
    let read = read_codex_config::<CodexPermissionConfig>(
        connection,
        Some(&settings.working_directory),
        false,
    )
    .await?;
    let level = posture.level(
        read.config.permissions.as_ref(),
        approvals
            .as_ref()
            .and_then(|approvals| approvals.approval_policy.as_ref()),
        approvals
            .as_ref()
            .and_then(|approvals| approvals.approvals_reviewer.as_deref()),
    )?;
    Ok(Some(CodexProfileFallback {
        profile: profile.unwrap_or_else(|| "none".to_owned()),
        level: (level != settings.level).then_some(level),
    }))
}

impl CodexSessionRecord {
    /// Notes the profile Codex runs the record's conversation under now it started, resumed or
    /// forked: the one its level asked for where `fallback` is `None`, else the one Codex fell back
    /// to, whose level, where it differs, waits to be handed to the daemon's follow.
    pub(crate) fn note_running_profile(&mut self, fallback: Option<CodexProfileFallback>) {
        let (profiles, level) = match fallback {
            None => (
                CodexThreadPermissionProfiles::established(&self.thread_settings),
                None,
            ),
            Some(fallback) => (
                CodexThreadPermissionProfiles::running(fallback.profile),
                fallback.level,
            ),
        };
        self.permission_profiles = profiles;
        self.fallback_level = level.map(|level| LevelFallback {
            level,
            needs_follow: true,
        });
    }
}

/// Hands the level `record`'s conversation fell back to, once, to the daemon's follow, which reads
/// it from the record's view, so the view is shown first: on the driver's tasks, once every resume
/// of the session settled, so the follow reads the session live. With no follower registered
/// nothing is followed, and a failed follow is logged.
pub(crate) fn follow_owed_fallback_level(
    parts: &CodexDriverParts,
    record: &mut CodexSessionRecord,
) {
    let Some(fallback) = record.fallback_level.as_mut() else {
        return;
    };
    if !std::mem::take(&mut fallback.needs_follow) {
        return;
    }
    let session_id = record.session_id;
    let slots = Arc::clone(&parts.slots);
    let followers = Arc::clone(&parts.ports.session_level_followers);
    parts.tasks.spawn(async move {
        slots.settle(session_id).await;
        let Some(follower) = followers.port().cloned() else {
            return;
        };
        if let Err(error) = follower.follow_reported_level(session_id).await {
            tracing::warn!(
                %session_id,
                error = &*error as &(dyn Error + 'static),
                "the level codex fell back to could not be stored as the session's"
            );
        }
    });
}
