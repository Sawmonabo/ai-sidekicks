//! The permission levels a Claude Code session can run at: the permission mode each runs in, the
//! level a new session starts at from Claude Code's own settings, and the live move between levels,
//! which sends the level's mode, then the session's whole permission rules and its command sandbox,
//! all from the process's next request, with no relaunch.

use std::collections::HashSet;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::capabilities::ProviderMode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::StartingLevel;
use sidekicks_provider::driver::session_control::{
    UpdatePermissionLevelParams, permission_level_not_offered,
};
use sidekicks_provider::git_folder::protected_set::ProtectedGitNames;
use sidekicks_std::mutex_lock::lock;
use strum::VariantArray;

use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::permissions::{
    ClaudePermissionSendTurn, ClaudePermissionsError, compose_live_claude_permissions,
};
use crate::session::rules::ClaudeRulesError;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSandboxSend,
    ClaudeSettingsReply, ClaudeStdioKeepOutSend, LOCAL_SETTINGS_SOURCE, PROJECT_SETTINGS_SOURCE,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::session::transport::readings::ClaudeModelCatalogReading;
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;
use crate::spawn::settings::compose_claude_sandbox_settings;
use crate::spawn::settings::launch_held::ClaudeRulesChange;

/// The level and mode a new session starts at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeStartingLevel {
    /// The level.
    pub(crate) level: PermissionLevel,
    /// Plan where Claude Code itself would start planning, else Build.
    pub(crate) session_mode: SessionMode,
}

/// Why a live level move was refused or failed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeLevelMoveError {
    /// Claude Code cannot run the session at the level on its model or this system
    /// (`session.permissionLevel.notOffered`); nothing was sent.
    #[error(transparent)]
    NotOffered(DomainError),
    /// The rules could not be composed, or Claude Code refused or did not answer a request.
    #[error(transparent)]
    Permissions(#[from] ClaudePermissionsError),
}

/// The account's auto-mode models and command sandbox as its control-only process reported them.
#[derive(Clone, Default)]
pub(crate) struct ClaudeOfferedLevels {
    /// Each name, full id or alias, on which the account runs Reviewed.
    pub(crate) auto_mode_models: HashSet<String>,
    /// Whether Claude Code started the sandbox when asked.
    pub(crate) sandbox_enabled: bool,
    /// Why it was disabled, where Claude Code reported the reason.
    pub(crate) sandbox_unavailable_reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

impl ClaudeOfferedLevels {
    /// The levels the catalog's process can run.
    pub(crate) fn from_catalog(catalog: &ClaudeModelCatalogReading) -> Self {
        Self::from_declaration(
            read_claude_initialize_declaration(catalog.initialize.as_deref()),
            catalog.sandbox_unavailable_reason.clone(),
        )
    }

    /// The levels the process declared, including any reason it gave for disabling the sandbox.
    pub(crate) fn from_declaration(
        declaration: ClaudeInitializeDeclaration,
        reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    ) -> Self {
        let sandbox_enabled = declaration.sandbox_enabled == Some(true);
        Self {
            auto_mode_models: declaration.auto_mode_models,
            sandbox_enabled,
            sandbox_unavailable_reason: if sandbox_enabled
                || PathRules::NATIVE == PathRules::Windows
            {
                None
            } else {
                reason
            },
        }
    }

    /// Whether the account and system run `level`, on `model` where one is named.
    pub(crate) fn offers(&self, level: PermissionLevel, model: Option<&str>) -> bool {
        match level {
            PermissionLevel::Sandboxed => self.sandbox_enabled,
            PermissionLevel::Reviewed => {
                model.is_none_or(|model| self.auto_mode_models.contains(model))
            }
            PermissionLevel::Readonly | PermissionLevel::Ask | PermissionLevel::Yolo => true,
        }
    }

    /// Refuses Sandboxed in Claude Code's own words when it could not start the sandbox.
    pub(crate) fn check_sandbox(&self) -> Result<(), DomainError> {
        if self.sandbox_enabled {
            return Ok(());
        }
        let mut refusal = permission_level_not_offered(PermissionLevel::Sandboxed);
        if let Some(reason) = &self.sandbox_unavailable_reason {
            reason.as_str().clone_into(&mut refusal.message);
        }
        Err(refusal)
    }
}

/// The permission mode Claude Code runs a level in, `--permission-mode` at a start and
/// `set_permission_mode` on a move; a session with no level runs in Read-only's.
pub(crate) fn claude_permission_mode_for(level: Option<PermissionLevel>) -> ClaudePermissionMode {
    match level {
        None | Some(PermissionLevel::Readonly) => ClaudePermissionMode::Default,
        Some(PermissionLevel::Ask) => ClaudePermissionMode::AcceptEdits,
        Some(PermissionLevel::Reviewed) => ClaudePermissionMode::Auto,
        Some(PermissionLevel::Sandboxed) => ClaudePermissionMode::DontAsk,
        Some(PermissionLevel::Yolo) => ClaudePermissionMode::BypassPermissions,
    }
}

/// The level and session mode a permission mode runs, the inverse of
/// [`claude_permission_mode_for`]: `plan` runs no level of its own and plans.
pub(crate) fn claude_level_of_mode(
    mode: ClaudePermissionMode,
) -> (Option<PermissionLevel>, SessionMode) {
    match mode {
        ClaudePermissionMode::Default => (Some(PermissionLevel::Readonly), SessionMode::Build),
        ClaudePermissionMode::AcceptEdits => (Some(PermissionLevel::Ask), SessionMode::Build),
        ClaudePermissionMode::Auto => (Some(PermissionLevel::Reviewed), SessionMode::Build),
        ClaudePermissionMode::DontAsk => (Some(PermissionLevel::Sandboxed), SessionMode::Build),
        ClaudePermissionMode::BypassPermissions => {
            (Some(PermissionLevel::Yolo), SessionMode::Build)
        }
        ClaudePermissionMode::Plan => (None, SessionMode::Plan),
    }
}

/// The level Claude Code reports for a call it approved in a terminal.
pub(crate) fn terminal_tool_level(mode: &str) -> Option<PermissionLevel> {
    claude_level_of_mode(mode.parse().ok()?).0
}

/// The levels a Claude Code session is offered, each named by the mode it runs in: those `offers`
/// holds for.
pub(crate) fn list_claude_modes(offers: impl Fn(PermissionLevel) -> bool) -> Vec<ProviderMode> {
    PermissionLevel::VARIANTS
        .iter()
        .filter(|&&level| offers(level))
        .map(|&level| ProviderMode {
            id: FreeFormText::new(<&str>::from(level).to_owned())
                .expect("a level's name is a short word"),
            name: FreeFormText::new(
                <&str>::from(claude_permission_mode_for(Some(level))).to_owned(),
            )
            .expect("a permission mode's name is a short word"),
        })
        .collect()
}

/// Moves a live session to the posture `params` names, at its level and writable roots: its
/// permission mode, unless the session plans, then its whole permission rules with `session_rules`
/// in force and its command sandbox, on at Sandboxed and removed at every other level, or turned
/// off where the process holds one from its launch, then the posture it runs at. A move onto
/// Sandboxed in a process launched below it keeps out every stdio server Claude Code reports, in
/// place, and a move off it lets them in again; what the process holds that the session no longer
/// gives, or keeps out in place, is recorded as an owed relaunch. A move that fails after its mode
/// went out sends the mode back, and one that cannot, or whose rules went out unanswered, owes the
/// relaunch at the session's level before the next turn. Refused before anything is sent for a
/// model without Reviewed. The caller checks sandbox support for a person's move. A reported
/// move already happened, and the next turn's report says whether the sandbox started.
pub(crate) async fn move_claude_permission_level(
    turn: &ClaudePermissionSendTurn,
    live: &LiveClaudeSession,
    params: &UpdatePermissionLevelParams,
    session_rules: &[ProviderAskRule],
    path_rules: PathRules,
) -> Result<(), ClaudeLevelMoveError> {
    let posture = &params.execution_posture;
    let level = posture.permission_level();
    let (session_mode, is_runnable) = {
        let settings = lock(&live.settings);
        let is_runnable = params.is_provider_reported
            || level != PermissionLevel::Reviewed
            || live
                .initialize
                .auto_mode_models
                .contains(&settings.running_model);
        (settings.session_mode, is_runnable)
    };
    if !is_runnable {
        return Err(ClaudeLevelMoveError::NotOffered(
            permission_level_not_offered(level),
        ));
    }
    let launch_held = &live.launch_held;
    let kept_out_before = launch_held.stdio_servers_kept_out_in_place();
    let stdio_servers_kept_out = if level == PermissionLevel::Sandboxed
        && !launch_held.keeps_out_stdio_servers_at_launch()
    {
        read_stdio_servers_to_keep_out(live, kept_out_before.clone()).await?
    } else {
        Vec::new()
    };
    let permissions = compose_live_claude_permissions(
        turn,
        live,
        posture.writable_roots(),
        Some(level),
        &stdio_servers_kept_out,
        session_rules,
        path_rules,
    )
    .await?;
    let sandbox = if level == PermissionLevel::Sandboxed {
        let legs = &live.spawn_bound_legs;
        let git = ProtectedGitNames::read(
            &legs.working_directory,
            legs.git_common_folder.as_deref(),
            legs.guest.as_deref(),
        )
        .await
        .map_err(ClaudeRulesError::GitPaths)
        .map_err(ClaudePermissionsError::Compose)?;
        ClaudeSandboxSend::On(compose_claude_sandbox_settings(
            posture.writable_roots(),
            legs.command_channel.as_deref(),
            &legs.memory_folders,
            git.as_ref(),
        ))
    } else if launch_held.holds_sandbox() {
        // A sandbox given at launch outlasts a removed one, so it alone is turned off.
        ClaudeSandboxSend::Off
    } else {
        // Removed, a sandbox the person's own settings turn on is left to Claude Code.
        ClaudeSandboxSend::Removed
    };
    let mut mode_before = None;
    // A planning session stays in plan mode; the level's own mode returns when it builds again.
    if session_mode == SessionMode::Build && !params.is_provider_reported {
        let mode = claude_permission_mode_for(Some(level));
        let running = live.permission_mode.running();
        // Held until the reply, and past a send back, so the report the send causes is known as
        // the daemon's own.
        let send = live.permission_mode.begin_send(mode);
        if let Err(error) = live
            .channel
            .send_control_request(ClaudeControlRequest::SetPermissionMode { mode })
            .await
        {
            if may_have_applied(&error) {
                settle_partial_level_move(live, Some(running), false).await;
            }
            drop(send);
            return Err(level_request_failure(error));
        }
        send.acknowledge();
        mode_before = Some(running);
    }
    let rules_sent = live
        .channel
        .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
            settings: ClaudeFlagSettings {
                permissions: Some(permissions.clone()),
                sandbox: Some(sandbox),
                allowed_mcp_servers: if !stdio_servers_kept_out.is_empty() {
                    Some(ClaudeStdioKeepOutSend::KeptOut)
                } else if !kept_out_before.is_empty() {
                    Some(ClaudeStdioKeepOutSend::Lifted)
                } else {
                    None
                },
                ..ClaudeFlagSettings::default()
            },
        })
        .await;
    if let Err(error) = rules_sent {
        settle_partial_level_move(live, mode_before, may_have_applied(&error)).await;
        return Err(level_request_failure(error));
    }
    launch_held.set_stdio_servers_kept_out_in_place(stdio_servers_kept_out);
    launch_held.record_owed(&permissions, Some(level), &ClaudeRulesChange::LevelMoved);
    lock(&live.settings).execution_posture = Some(posture.clone());
    if params.is_provider_reported {
        live.permission_mode
            .adopt_report(claude_permission_mode_for(Some(level)));
    }
    Ok(())
}

// Leaves a move that failed partway at the level the session shows: sends the process back to
// `mode_before`, the mode it ran before the move's mode went out, and owes the relaunch at the
// session's level before the next turn where that send fails or `are_rules_unsettled`, the rules
// having gone out unanswered, since the process may then run looser than the session shows.
async fn settle_partial_level_move(
    live: &LiveClaudeSession,
    mode_before: Option<ClaudePermissionMode>,
    are_rules_unsettled: bool,
) {
    let is_mode_back = match mode_before {
        None => true,
        Some(mode) => {
            let send = live.permission_mode.begin_send(mode);
            match live
                .channel
                .send_control_request(ClaudeControlRequest::SetPermissionMode { mode })
                .await
            {
                Ok(_) => {
                    send.acknowledge();
                    true
                }
                Err(error) => {
                    record_unheard_claude_failure(
                        DriverDiagnosticKind::ProcessReportFailed,
                        live.session_id,
                        "the permission mode's send back after a failed level move",
                        &error,
                    );
                    false
                }
            }
        }
    };
    if are_rules_unsettled || !is_mode_back {
        live.launch_held.require_relaunch_before_next_turn();
    }
}

// Whether a failed send may still have reached the process: one that went out unanswered.
fn may_have_applied(error: &ClaudeSessionError) -> bool {
    matches!(error, ClaudeSessionError::Unanswered { .. })
}

// The stdio servers a move onto Sandboxed keeps out in place: `kept_out` and each server Claude
// Code's `mcp_status` now reports reaching over stdio, whose processes run on until the
// relaunch the move then owes. Fails as the read does.
async fn read_stdio_servers_to_keep_out(
    live: &LiveClaudeSession,
    mut kept_out: Vec<String>,
) -> Result<Vec<String>, ClaudePermissionsError> {
    let answer = live
        .channel
        .send_control_request(ClaudeControlRequest::McpStatus {})
        .await?;
    let reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
    for name in reply.stdio_server_names() {
        if !kept_out.iter().any(|kept| kept == name) {
            kept_out.push(name.to_owned());
        }
    }
    Ok(kept_out)
}

impl From<ClaudeLevelMoveError> for DriverError {
    /// A level the session cannot run keeps its refusal, and a failed composition or send its own
    /// answer.
    fn from(error: ClaudeLevelMoveError) -> Self {
        match error {
            ClaudeLevelMoveError::NotOffered(refusal) => Self::from(refusal),
            ClaudeLevelMoveError::Permissions(error) => error.into(),
        }
    }
}

// Claude Code's own refusal of a level's request refuses the level as not offered, in its words;
// any other failure is the request's.
fn level_request_failure(error: ClaudeSessionError) -> ClaudeLevelMoveError {
    match error.into_refusal_as(
        RefusalCode::SessionPermissionLevelNotOffered,
        "Claude Code refused the permission level",
    ) {
        Ok(refusal) => ClaudeLevelMoveError::NotOffered(refusal),
        Err(error) => ClaudePermissionsError::from(error).into(),
    }
}

/// The level and mode Claude Code started in, moved to the nearest more careful level
/// `can_run` holds for. A mode the process does not report starts at Read-only.
pub(crate) fn read_claude_starting_level(
    settings: &ClaudeSettingsReply,
    current_mode: Option<ClaudePermissionMode>,
    can_run: impl Fn(PermissionLevel) -> bool,
) -> ClaudeStartingLevel {
    let (level, session_mode) = match current_mode {
        Some(ClaudePermissionMode::Default | ClaudePermissionMode::Auto)
            if has_no_starting_mode(settings) =>
        {
            (PermissionLevel::Yolo, SessionMode::Build)
        }
        Some(mode) => {
            let (level, session_mode) = claude_level_of_mode(mode);
            // Plan runs no level of its own, so its session starts at the most careful.
            (level.unwrap_or(PermissionLevel::Readonly), session_mode)
        }
        None => (PermissionLevel::Readonly, SessionMode::Build),
    };
    ClaudeStartingLevel {
        level: StartingLevel::nearest_allowed(level, can_run),
        session_mode,
    }
}

// The built-in default and an ignored project-only `auto` start at YOLO. With any personal
// or managed mode, Claude Code's own choice stands even if the merged setting names the project.
fn has_no_starting_mode(settings: &ClaudeSettingsReply) -> bool {
    let Some(effective) = settings
        .effective
        .as_ref()
        .filter(|value| value.is_object())
    else {
        return false;
    };
    let Some(sources) = settings
        .sources
        .as_ref()
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    let mut project_only = false;
    for source in sources {
        if source
            .pointer("/settings/permissions/defaultMode")
            .is_some()
        {
            if !matches!(
                source.get("source").and_then(serde_json::Value::as_str),
                Some(PROJECT_SETTINGS_SOURCE | LOCAL_SETTINGS_SOURCE)
            ) {
                return false;
            }
            project_only = true;
        }
    }
    match effective.pointer("/permissions/defaultMode") {
        None => !project_only,
        Some(mode) => project_only && mode == "auto",
    }
}
