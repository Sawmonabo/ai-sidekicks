//! The permission levels a Claude Code session can run at: the permission mode each runs in, the
//! level a new session starts at from Claude Code's own settings, and the live move between levels,
//! which sends the level's mode, then the session's whole permission rules and its command sandbox,
//! all from the process's next request, with no relaunch.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::capabilities::ProviderMode;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::driver::command_sandbox::CommandSandboxAvailability;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::{
    UpdatePermissionLevelParams, permission_level_not_offered,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::SettleFailures;
use strum::VariantArray;

use crate::DESCRIPTOR;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::permissions::{
    ClaudePermissionSendTurn, ClaudePermissionsError, compose_live_claude_permissions,
};
use crate::session::settings_file::{
    ClaudeSettingsReadError, ClaudeSettingsSource, ClaudeSettingsSources, read_claude_setting,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionMode, ClaudeSandboxSend,
    ClaudeStdioKeepOutSend,
};
use crate::session::transport::mcp_status::ClaudeMcpStatusReply;
use crate::spawn::settings::compose_claude_sandbox_settings;
use crate::spawn::settings::launch_held::ClaudeRulesChange;

// The key a session's starting mode is read from.
const DEFAULT_MODE_KEY_PATH: [&str; 2] = ["permissions", "defaultMode"];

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

/// What a live level move left to tell the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeLevelMoved {
    /// Claude Code reported running Sandboxed where the sandbox cannot start, so its commands
    /// fail rather than run unsandboxed.
    pub(crate) sandbox_unavailable: bool,
}

/// How the driver checks whether Claude Code's command sandbox runs where a process environment
/// and a working folder name; production's is [`check_claude_command_sandbox`].
pub(crate) type ClaudeCommandSandboxCheck =
    fn(&[(String, String)], &Path) -> io::Result<CommandSandboxAvailability>;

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

/// The descriptor's check of Claude Code's command sandbox, which the driver runs in production.
pub(crate) fn check_claude_command_sandbox(
    environment: &[(String, String)],
    working_folder: &Path,
) -> io::Result<CommandSandboxAvailability> {
    DESCRIPTOR.can_run_command_sandbox(environment, working_folder, &[])
}

/// Whether Claude Code's command sandbox runs in the place `spawn_environment` and
/// `working_folder` name, by the check `sources` carry, run on their spawner thread, which the
/// namespace check needs. A check that fails is recorded, against `session_id` where one is named,
/// and answers no, so Sandboxed is never offered on a guess.
pub(crate) async fn read_claude_sandbox_support(
    sources: &ClaudeSpawnSources,
    spawn_environment: &[(String, String)],
    working_folder: &Path,
    session_id: Option<SessionId>,
) -> bool {
    let environment = spawn_environment.to_vec();
    let folder = working_folder.to_path_buf();
    let check = sources.command_sandbox_check;
    let checked = sources
        .spawner
        .run(move || check(&environment, &folder))
        .await
        .and_then(|answer| answer);
    match checked {
        Ok(CommandSandboxAvailability::Runs) => true,
        // Claude Code has no service of its own to ask, so its descriptor never answers that.
        Ok(
            CommandSandboxAvailability::CannotRun(_) | CommandSandboxAvailability::AskTheService,
        ) => false,
        Err(error) => {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the command sandbox check",
                &error,
            );
            false
        }
    }
}

/// Whether a process on `running_model` can run at `level`: Reviewed only on a model whose
/// `initialize` reply offered auto mode, `auto_mode_models`, and Sandboxed only where
/// `can_run_sandbox`.
pub(crate) fn can_run_claude_level(
    level: PermissionLevel,
    running_model: &str,
    auto_mode_models: &HashSet<String>,
    can_run_sandbox: bool,
) -> bool {
    is_offered_on_system(level, can_run_sandbox)
        && (level != PermissionLevel::Reviewed || auto_mode_models.contains(running_model))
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
/// level the model or system cannot run. A move that follows a mode Claude Code reported running
/// sends no mode and is never refused, since Claude Code runs it already; it takes that mode as
/// the one the process runs, and at Sandboxed where the sandbox cannot start it answers
/// `sandbox_unavailable`. Runs holding the session's turn to send its permissions, `turn`, under
/// which `session_rules` were read.
pub(crate) async fn move_claude_permission_level(
    turn: &ClaudePermissionSendTurn,
    live: &LiveClaudeSession,
    params: &UpdatePermissionLevelParams,
    can_run_sandbox: bool,
    session_rules: &[ProviderAskRule],
    path_rules: PathRules,
) -> Result<ClaudeLevelMoved, ClaudeLevelMoveError> {
    let posture = &params.execution_posture;
    let level = posture.permission_level();
    let (session_mode, is_runnable) = {
        let settings = lock(&live.settings);
        let is_runnable = params.is_provider_reported
            || can_run_claude_level(
                level,
                &settings.running_model,
                &live.initialize.auto_mode_models,
                can_run_sandbox,
            );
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
    let sandbox = if level == PermissionLevel::Sandboxed {
        ClaudeSandboxSend::On(compose_claude_sandbox_settings(
            posture.writable_roots(),
            live.spawn_bound_legs.command_channel.as_deref(),
            &live.spawn_bound_legs.memory_folders,
        ))
    } else if launch_held.holds_sandbox() {
        // A sandbox given at launch outlasts a removed one, so it alone is turned off.
        ClaudeSandboxSend::Off
    } else {
        // Removed, a sandbox the person's own settings turn on is left to Claude Code.
        ClaudeSandboxSend::Removed
    };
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
    if !params.is_provider_reported {
        return Ok(ClaudeLevelMoved {
            sandbox_unavailable: false,
        });
    }
    live.permission_mode
        .adopt_report(claude_permission_mode_for(Some(level)));
    Ok(ClaudeLevelMoved {
        sandbox_unavailable: level == PermissionLevel::Sandboxed && !can_run_sandbox,
    })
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
        live.launch_held.record_unsettled_level();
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

/// The level a new session starts at from `permissions.defaultMode`, read by Claude Code's own
/// precedence: the managed settings, then the project's local and shared files, then the person's
/// own; `can_run` answers whether the session's provider, account and model run a level. Fails
/// with every settings file that could not be read, since it may have set the mode.
pub(crate) async fn read_claude_starting_level(
    sources: &ClaudeSettingsSources<'_>,
    can_run: impl Fn(PermissionLevel) -> bool,
) -> Result<ClaudeStartingLevel, SettleFailures<ClaudeSettingsReadError>> {
    let default_mode = read_claude_setting(sources, &DEFAULT_MODE_KEY_PATH, |value| {
        value.as_str().map(str::to_owned)
    })
    .await?;
    Ok(claude_starting_level(
        default_mode
            .as_ref()
            .map(|(source, mode)| (*source, mode.as_str())),
        can_run,
    ))
}

// The level and mode `default_mode` starts a session at, from the file that set it, moved to the
// nearest more careful level `can_run` holds for: Claude Code ignores `auto` and
// `bypassPermissions` in a project's own files, starting as with nothing set and in its manual
// mode, and a mode no level matches starts at the most careful level.
fn claude_starting_level(
    default_mode: Option<(ClaudeSettingsSource, &str)>,
    can_run: impl Fn(PermissionLevel) -> bool,
) -> ClaudeStartingLevel {
    let (level, session_mode) = match default_mode {
        None => (PermissionLevel::Yolo, SessionMode::Build),
        Some((source, mode)) => match (mode.parse::<ClaudePermissionMode>(), source) {
            (Ok(ClaudePermissionMode::Auto), ClaudeSettingsSource::Project) => {
                (PermissionLevel::Yolo, SessionMode::Build)
            }
            // A project's `bypassPermissions` and any unknown mode start in the manual mode.
            (Ok(ClaudePermissionMode::BypassPermissions), ClaudeSettingsSource::Project)
            | (Err(_), _) => (PermissionLevel::Readonly, SessionMode::Build),
            (Ok(mode), _) => {
                let (level, session_mode) = claude_level_of_mode(mode);
                // Plan runs no level of its own, so its session starts at the most careful.
                (level.unwrap_or(PermissionLevel::Readonly), session_mode)
            }
        },
    };
    let rank = PermissionLevel::VARIANTS
        .iter()
        .position(|listed| *listed == level)
        .expect("every level is in the level list");
    ClaudeStartingLevel {
        // The list runs from the most careful level, so the nearest more careful is the last
        // runnable one at or before it.
        level: PermissionLevel::VARIANTS[..=rank]
            .iter()
            .rev()
            .copied()
            .find(|&candidate| can_run(candidate))
            .unwrap_or(PermissionLevel::Readonly),
        session_mode,
    }
}

/// Whether this system offers `level` at all: Sandboxed needs Claude Code's command sandbox, which
/// runs here where `can_run_sandbox`.
pub(crate) fn is_offered_on_system(level: PermissionLevel, can_run_sandbox: bool) -> bool {
    level != PermissionLevel::Sandboxed || can_run_sandbox
}
