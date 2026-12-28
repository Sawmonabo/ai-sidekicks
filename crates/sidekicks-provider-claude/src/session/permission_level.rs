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
    ClaudePermissionMode, ClaudeSandboxSend, ClaudeSettingsReply, LOCAL_SETTINGS_SOURCE,
    PROJECT_SETTINGS_SOURCE,
};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::readings::ClaudeModelCatalogReading;
use crate::spawn::launch::initialize_reply::read_claude_initialize_declaration;
use crate::spawn::settings::launch_held::ClaudeRulesChange;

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
            other @ (SandboxReadiness::Unsupported
            | SandboxReadiness::Refused(_)
            | SandboxReadiness::Unread) => other,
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

/// Plan temporarily takes precedence over the permission level's Build mode.
pub(super) fn claude_permission_mode_for_session(
    mode: SessionMode,
    level: Option<PermissionLevel>,
) -> ClaudePermissionMode {
    match mode {
        SessionMode::Plan => ClaudePermissionMode::Plan,
        SessionMode::Build => claude_permission_mode_for(level),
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
    pub(crate) async fn can_use_auto_declaration(&self, account: &ProviderAccountId) -> bool {
        self.account.is_launched_on(account)
            && self.permission_mode.current_login(account).await
            && !self.launch_held.requires_relaunch_before_next_turn()
            && self.account.read().as_ref() == Some(account)
    }

    /// Applying Reviewed also requires the process's current model to support it.
    pub(crate) async fn offers_reviewed(&self, account: &ProviderAccountId) -> bool {
        self.can_use_auto_declaration(account).await
            && self
                .initialize
                .auto_mode_models
                .contains(&lock(&self.settings).running_model)
    }
}

/// Moves a live session to the posture `params` names, at its level and writable roots: its
/// permission mode, unless the session plans, then its whole permission rules with `session_rules`
/// in force and its command sandbox. A move that fails after its mode
/// went out sends the mode back, and one that cannot, or whose rules went out unanswered, owes the
/// relaunch at the session's level before the next turn. Refused before anything is sent for a
/// model without Reviewed. The caller checks sandbox support for a person's move. A reported
/// move already happened, and the next turn's report says whether the sandbox started.
pub(crate) async fn move_claude_permission_level(
    turn: &ClaudePermissionSendTurn,
    live: &LiveClaudeSession,
    params: &UpdatePermissionLevelParams,
    session_rules: &[ProviderAskRule],
) -> Result<(), DriverError> {
    let posture = &params.execution_posture;
    let level = posture.permission_level();
    let session_mode = params
        .check
        .as_ref()
        .and_then(|check| check.report_mode(params.is_provider_reported))
        .unwrap_or_else(|| lock(&live.settings).session_mode);
    let launch_held = &live.launch_held;
    let permissions =
        compose_live_claude_permissions(turn, live, Some(posture), session_rules).await?;
    let sandbox = if level == PermissionLevel::Sandboxed {
        ClaudeSandboxSend::On(
            live.spawn_bound_legs
                .live_sandbox(posture)
                .await
                .map_err(ClaudePermissionsError::Compose)?,
        )
    } else if launch_held.holds_sandbox() {
        ClaudeSandboxSend::Off
    } else {
        // A sandbox the person's own settings turn on is left to Claude Code.
        ClaudeSandboxSend::Removed
    };
    if level == PermissionLevel::Reviewed
        && !live
            .offers_reviewed(&live.admitted_provider_account_id())
            .await
    {
        return Err(permission_level_not_offered(level).into());
    }
    live.verify_permission(params.check.as_ref()).await?;
    let mode = claude_permission_mode_for_session(session_mode, Some(level));
    // Plan stays in effect unless the process has moved away from it.
    let reported_auto = live.permission_mode.newest_report() == Some(ClaudePermissionMode::Auto);
    let mode_before = if !params.is_provider_reported
        && (session_mode == SessionMode::Build
            || reported_auto
            || live.permission_mode.running() != ClaudePermissionMode::Plan)
    {
        let before = live
            .move_permission_mode(mode, reported_auto)
            .await
            .map_err(level_request_failure)?
            .ok_or_else(|| permission_level_not_offered(level))?;
        Some(before)
    } else {
        None
    };
    if let Err(error) = permissions
        .send(&ClaudeRulesChange::LevelMoved, Some(sandbox))
        .await
    {
        let uncertain = matches!(error, ClaudeSessionError::Unanswered { .. });
        settle_partial_move(live, mode_before, uncertain).await;
        return Err(level_request_failure(error));
    }
    if params.is_provider_reported {
        live.verify_permission(params.check.as_ref()).await?;
        live.permission_mode.adopt_report(mode)?;
    }
    let mut settings = lock(&live.settings);
    settings.execution_posture = Some(posture.clone());
    settings.session_mode = session_mode;
    Ok(())
}

// Claude Code's own refusal of a level's request refuses the level as not offered, in its words;
// any other failure is the request's.
fn level_request_failure(error: ClaudeSessionError) -> DriverError {
    match error.into_refusal_as(
        RefusalCode::SessionPermissionLevelNotOffered,
        "Claude Code refused the permission level",
    ) {
        Ok(refusal) => refusal.into(),
        Err(error) => error.into(),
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
