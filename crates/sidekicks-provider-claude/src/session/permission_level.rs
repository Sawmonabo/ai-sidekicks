//! The permission levels a Claude Code session can run at: the permission mode each runs in, the
//! level a new session starts at from Claude Code's own settings, and the live move between levels,
//! which sends the level's mode, then the session's whole permission rules and its command sandbox,
//! all from the process's next request, with no relaunch.

use std::collections::HashSet;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderMode;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    PermissionCheck, StartingLevel, UpdatePermissionLevelParams, permission_level_not_offered,
};
use sidekicks_std::mutex_lock::lock;
use strum::VariantArray;

use crate::session::controls::claude_full_model_id;
use crate::session::errors::ClaudeSessionError;
use crate::session::permission_mode::settle_partial_move;
use crate::session::permissions::{
    ClaudePermissionSendTurn, ClaudePermissionsError, compose_live_claude_permissions,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSandboxSend,
    ClaudeSettingsReply, ClaudeStdioKeepOutSend, LOCAL_SETTINGS_SOURCE, PROJECT_SETTINGS_SOURCE,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::session::transport::readings::ClaudeModelCatalogReading;
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;
use crate::spawn::settings::launch_held::{ClaudeHeldPrograms, ClaudeRulesChange};

/// The level and mode a new session starts at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeStartingLevel {
    /// The mode Claude selected before applying the current model's restrictions.
    pub(crate) requested_level: PermissionLevel,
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
    /// The checked session or the latest report changed before the move.
    #[error(transparent)]
    Changed(#[from] DriverError),
    /// The rules could not be composed, or Claude Code refused or did not answer a request.
    #[error(transparent)]
    Permissions(#[from] ClaudePermissionsError),
}

/// Native Windows has no Claude Code command sandbox. A WSL session runs on Linux.
pub(crate) fn supports_claude_sandbox(guest: bool) -> bool {
    guest || PathRules::NATIVE != PathRules::Windows
}

// Interpret the startup switch only where this process required its own sandbox.
fn required_sandbox(enabled: Option<bool>) -> SandboxReadiness {
    match enabled {
        Some(true) => SandboxReadiness::Ready,
        Some(false) => SandboxReadiness::refused("Claude Code reports its sandbox is off"),
        None => SandboxReadiness::Unread,
    }
}

/// Leave an unknown level visible, but require confirmation on the process taking the turn.
pub(crate) fn confirm_started_sandbox(enabled: Option<bool>) -> Result<(), DomainError> {
    let status = required_sandbox(enabled);
    if status == SandboxReadiness::Unread {
        return Err(permission_level_not_offered(PermissionLevel::Sandboxed));
    }
    status.check()
}

/// The account's auto-mode models and command sandbox as its control-only process reported them.
#[derive(Clone)]
pub(crate) struct ClaudeOfferedLevels {
    /// Each name, full id or alias, on which the account runs Reviewed.
    pub(crate) auto_mode_models: HashSet<String>,
    /// The result of requiring a sandbox on the catalog start.
    pub(crate) sandbox: SandboxReadiness,
}

impl ClaudeOfferedLevels {
    /// A failed read cannot prove a level unavailable or establish Auto eligibility.
    pub(crate) fn unread(guest: bool) -> Self {
        Self {
            sandbox: if supports_claude_sandbox(guest) {
                SandboxReadiness::Unread
            } else {
                SandboxReadiness::Unsupported
            },
            auto_mode_models: HashSet::new(),
        }
    }

    /// The levels the catalog's process can run.
    pub(crate) fn from_catalog(catalog: &ClaudeModelCatalogReading) -> Self {
        Self::from_declaration(
            read_claude_initialize_declaration(catalog.initialize.as_deref()),
            catalog.sandbox.clone(),
        )
    }

    /// The levels the process declared, including any reason it gave for disabling the sandbox.
    pub(crate) fn from_declaration(
        declaration: ClaudeInitializeDeclaration,
        sandbox: SandboxReadiness,
    ) -> Self {
        let sandbox = match sandbox {
            SandboxReadiness::Ready => required_sandbox(declaration.sandbox_enabled),
            other => other,
        };
        Self {
            auto_mode_models: declaration.auto_mode_models,
            sandbox,
        }
    }

    /// A refused sandbox stays visible with the provider's reason.
    pub(crate) fn shows(&self, level: PermissionLevel, model: Option<&str>) -> bool {
        self.offers(level, model)
            || (level == PermissionLevel::Sandboxed && self.sandbox.is_supported())
    }

    /// Whether the account and system run `level`, on `model` where one is named.
    pub(crate) fn offers(&self, level: PermissionLevel, model: Option<&str>) -> bool {
        match level {
            PermissionLevel::Sandboxed => self.sandbox.is_selectable(),
            PermissionLevel::Reviewed => {
                model.is_none_or(|model| self.auto_mode_models.contains(model))
            }
            PermissionLevel::Readonly | PermissionLevel::Ask | PermissionLevel::Yolo => true,
        }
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

/// Include a disabled level only when the provider supports it on this system.
pub(crate) fn list_claude_modes(
    offered: &ClaudeOfferedLevels,
    model: Option<&str>,
) -> Vec<ProviderMode> {
    PermissionLevel::VARIANTS
        .iter()
        .filter(|&&level| offered.shows(level, model))
        .map(|&level| ProviderMode {
            id: FreeFormText::new(<&str>::from(level).to_owned())
                .expect("a level's name is a short word"),
            name: FreeFormText::new(
                <&str>::from(claude_permission_mode_for(Some(level))).to_owned(),
            )
            .expect("a permission mode's name is a short word"),
            unavailable_reason: if level == PermissionLevel::Sandboxed {
                offered.sandbox.reason()
            } else {
                None
            },
        })
        .collect()
}

impl LiveClaudeSession {
    /// Check the actual process after any queued waits. A restart cannot
    /// borrow a previous launch's report or another account's Auto reading.
    pub(crate) async fn verify_permission(
        &self,
        check: Option<&PermissionCheck>,
    ) -> Result<(), DriverError> {
        let Some(check) = check else {
            return Ok(());
        };
        let model = lock(&self.settings).running_model.clone();
        let (account, admitted) = self
            .account
            .admission()
            .ok_or_else(PermissionCheck::expired)?;
        let selected = check
            .selected_settings()
            .map_or(model.as_str(), |choice| choice.model.as_str());
        check.verify(&account, selected).await?;
        if admitted.upgrade().is_none() || lock(&self.settings).running_model != model {
            return Err(PermissionCheck::expired().into());
        }
        check.verify_report(
            Some(self.process_identity),
            self.permission_mode.reported_level(),
            claude_level_of_mode(self.permission_mode.running()),
        )?;
        // The selected model can be ahead of the running model. Wait for set_model
        // acceptance before upgrading, without treating the old declaration as a grant.
        if check.matches_level(PermissionLevel::Reviewed)
            && claude_full_model_id(&self.initialize, selected)
                != claude_full_model_id(&self.initialize, &model)
        {
            return Err(permission_level_not_offered(PermissionLevel::Reviewed).into());
        }
        Ok(())
    }

    /// A different payer cannot borrow a running process's declaration of Auto.
    pub(crate) async fn offers_reviewed(&self, account: &ProviderAccountId) -> bool {
        self.permission_mode.current_login(account).await
            && !self.launch_held.requires_relaunch_before_next_turn()
            && self.account.read().as_ref() == Some(account)
            && self.account.is_launched_on(account)
            && self
                .initialize
                .auto_mode_models
                .contains(&lock(&self.settings).running_model)
    }
}

/// Moves a live session to the posture `params` names, at its level and writable roots: its
/// permission mode, unless the session plans, then its whole permission rules with `session_rules`
/// in force and its command sandbox. A protected entry holds its stricter sandbox until
/// idle replacement. A move onto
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
    let session_mode = params
        .check
        .as_ref()
        .and_then(|check| check.report_mode(params.is_provider_reported))
        .unwrap_or_else(|| lock(&live.settings).session_mode);
    let launch_held = &live.launch_held;
    let kept_out_before = launch_held.held_programs();
    let stdio_servers_kept_out =
        if level == PermissionLevel::Sandboxed && !launch_held.holds_sandbox() {
            let held = kept_out_before.as_deref().cloned().unwrap_or_default();
            Some(read_stdio_servers_to_keep_out(live, held).await?)
        } else {
            None
        };
    let names: Vec<_> = stdio_servers_kept_out
        .iter()
        .flat_map(|held| held.keys().cloned())
        .collect();
    let (permissions, grant) = compose_live_claude_permissions(
        turn,
        live,
        posture.writable_roots(),
        Some(level),
        &names,
        session_rules,
        path_rules,
    )
    .await?;
    let protected = launch_held.protects_programs();
    let sandbox = if level == PermissionLevel::Sandboxed {
        Some(ClaudeSandboxSend::On(
            live.spawn_bound_legs
                .live_sandbox(posture)
                .await
                .map_err(ClaudePermissionsError::Compose)?,
        ))
    } else if protected {
        // This process still uses the protected prefix. Removing native isolation
        // would also remove the evidence that identifies its Bash commands.
        None
    } else if launch_held.holds_sandbox() {
        Some(ClaudeSandboxSend::Off)
    } else {
        // A sandbox the person's own settings turn on is left to Claude Code.
        Some(ClaudeSandboxSend::Removed)
    };
    if level == PermissionLevel::Reviewed
        && !live
            .offers_reviewed(&live.admitted_provider_account_id())
            .await
    {
        return Err(ClaudeLevelMoveError::NotOffered(
            permission_level_not_offered(level),
        ));
    }
    live.verify_permission(params.check.as_ref()).await?;
    let scope_changed = lock(&live.settings).execution_posture.as_ref() != Some(posture);
    let resources = scope_changed.then(|| live.invalidate_resource_programs());
    let retains_launch = protected
        && (level != PermissionLevel::Sandboxed
            || live.spawn_bound_legs.execution_posture.as_ref() == Some(posture));
    if scope_changed
        && !retains_launch
        && let Some(programs) = live.suspend_programs()
    {
        // Applying flags does not disconnect existing stdio servers. A new
        // scope requires retirement of this launch even if a later send fails.
        launch_held.require_relaunch_before_next_turn();
        programs
            .retire()
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        live.verify_permission(params.check.as_ref()).await?;
    }
    let mut mode_before = None;
    // A planning session stays in plan mode; the level's own mode returns when it builds again.
    let reported_auto = live.permission_mode.newest_report() == Some(ClaudePermissionMode::Auto);
    if !params.is_provider_reported
        && (session_mode == SessionMode::Build
            || reported_auto
            || live.permission_mode.running() != ClaudePermissionMode::Plan)
    {
        let mode = if session_mode == SessionMode::Plan {
            ClaudePermissionMode::Plan
        } else {
            claude_permission_mode_for(Some(level))
        };
        let running = live.permission_mode.running();
        // Held until the reply, and past a send back, so the report the send causes is known as
        // the daemon's own.
        let mut send = live.permission_mode.begin_send(mode);
        match send
            .request(
                &*live.channel,
                reported_auto || running == ClaudePermissionMode::Auto,
            )
            .await
        {
            Ok(true) => send.acknowledge(),
            Ok(false) => {
                settle_partial_move(live, Some(running), false).await;
                return Err(ClaudeLevelMoveError::NotOffered(
                    permission_level_not_offered(level),
                ));
            }
            Err(error) => {
                if may_have_applied(&error) {
                    settle_partial_move(live, Some(running), false).await;
                }
                return Err(level_request_failure(error));
            }
        }
        mode_before = Some(running);
    }
    let rules_sent = live
        .channel
        .send_control_request_if(
            ClaudeControlRequest::ApplyFlagSettings {
                settings: ClaudeFlagSettings {
                    permissions: Some(permissions.clone()),
                    sandbox,
                    allowed_mcp_servers: if stdio_servers_kept_out.is_some() {
                        Some(ClaudeStdioKeepOutSend::KeptOut)
                    } else if kept_out_before.is_some() {
                        Some(ClaudeStdioKeepOutSend::Lifted)
                    } else {
                        None
                    },
                    ..ClaudeFlagSettings::default()
                },
            },
            grant,
            None,
        )
        .await;
    if let Err(error) = rules_sent {
        settle_partial_move(live, mode_before, may_have_applied(&error)).await;
        return Err(level_request_failure(error));
    }
    if stdio_servers_kept_out.as_ref() != kept_out_before.as_deref() {
        live.keep_out_programs(stdio_servers_kept_out);
    }
    launch_held.record_owed(&permissions, Some(level), &ClaudeRulesChange::LevelMoved);
    if params.is_provider_reported {
        live.verify_permission(params.check.as_ref()).await?;
        live.permission_mode
            .adopt_report(if session_mode == SessionMode::Plan {
                ClaudePermissionMode::Plan
            } else {
                claude_permission_mode_for(Some(level))
            })?;
    }
    let mut settings = lock(&live.settings);
    settings.execution_posture = Some(posture.clone());
    settings.session_mode = session_mode;
    drop(settings);
    if let Some(change) = resources {
        change.resume();
    }
    Ok(())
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
    mut kept_out: ClaudeHeldPrograms,
) -> Result<ClaudeHeldPrograms, ClaudePermissionsError> {
    let answer = live
        .channel
        .send_control_request(ClaudeControlRequest::McpStatus {})
        .await?;
    let reply = ClaudeMcpStatusReply::read(answer.response.as_deref());
    live.record_program_bindings(&reply, &mut kept_out);
    Ok(kept_out)
}

impl From<ClaudeLevelMoveError> for DriverError {
    /// A level the session cannot run keeps its refusal, and a failed composition or send its own
    /// answer.
    fn from(error: ClaudeLevelMoveError) -> Self {
        match error {
            ClaudeLevelMoveError::Changed(error) => error,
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
        requested_level: level,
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
