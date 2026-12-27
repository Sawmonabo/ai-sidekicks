//! Hands a live Claude Code process its session's standing rules, its own and its project's, by
//! resending the session's whole permissions document in its flag settings, which apply from the
//! next call; a project rule is also written into the local settings file Claude Code keeps for
//! each of the project's working folders, and its keep and revoke resend the permissions of every
//! live process of the project's sessions.

use std::error::Error;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use sidekicks_contracts::approval::RememberedRuleSense;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_provider::command::channel::prefix::ProgramChange;
use sidekicks_provider::driver::command_sandbox::stdio::StdioHelper;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::RuleFileChange;
use sidekicks_provider::driver::written_name::WrittenNameKind;
use sidekicks_provider::port::session_rules::SessionRulePort;
use sidekicks_std::cleanup_failures::CleanupFailures;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::OnceCell;

use crate::run::start::ClaudeRunStart;
use crate::session::added_folders::{
    ClaudeAddedFolderPlaces, ClaudeAddedFoldersError, read_claude_added_folders,
};
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::ignored_settings::{ClaudeSettingsReport, read_claude_managed_memory};
use crate::session::inspector_reads::{ClaudeMemoryAnswer, ClaudeMemoryRead};
use crate::session::mcp_server_readings::ClaudeResourceChange;
use crate::session::rules::{
    ClaudeProjectFolder, ClaudeRulesError, edit_kept_project_rule, remove_claude_project_rule,
    resolve_claude_local_settings_file, write_claude_project_rule,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudePermissionsDocument, ClaudeSettingsReply,
};
use crate::spawn::settings::launch_held::ClaudeRulesChange;
use crate::spawn::settings::{ClaudePermissionsRequest, compose_claude_permissions};
use crate::written_names::CLAUDE_WRITTEN_NAME_FORMS;

// Claude Code's own tools that list and read a tool server's resources, each kept from a server by
// a rule naming it.
const CLAUDE_MCP_RESOURCE_TOOLS: [&str; 3] = [
    "ListMcpResourcesTool",
    "ReadMcpResourceTool",
    "ReadMcpResourceDirTool",
];

// Each session's turn to send its permissions; see `hold_claude_permission_sends`.
static PERMISSION_SENDS: LazyLock<KeyedLock<SessionId>> = LazyLock::new(KeyedLock::new);

/// Why a standing rule could not be handed to Claude Code or taken out of force there.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudePermissionsError {
    /// The session's permissions document could not be composed; nothing was sent.
    #[error("the session's Claude Code permission rules could not be composed")]
    Compose(#[source] ClaudeRulesError),
    /// The folders the person's own settings add could not be read; nothing was sent.
    #[error(transparent)]
    AddedFolders(ClaudeAddedFoldersError),
    /// Claude Code refused or did not answer the request.
    #[error(transparent)]
    Session(#[from] ClaudeSessionError),
    /// A project rule could not be written into every working folder, and taking it back out of
    /// the ones written may have failed too.
    #[error(transparent)]
    ProjectRuleWrite(CleanupFailures<ClaudeRulesError>),
    /// A revoked project rule could not be taken out of the settings files that hold it.
    #[error(transparent)]
    ProjectRuleRemoval(ClaudeRulesError),
}

/// Where a project rule an answer made is written: every working folder of the project, each with
/// what Claude Code reads to place its local settings, and the session's own among them.
pub(crate) struct ClaudeProjectRuleFolders<'a> {
    /// Every working folder of the project.
    pub(crate) project_folders: &'a [ClaudeProjectFolder<'a>],
    /// The session's own working folder, whose file Claude Code writes an allow into itself.
    pub(crate) own_folder: &'a ClaudeProjectFolder<'a>,
    /// The home folder of the place the session runs in.
    pub(crate) home_folder: &'a Path,
}

/// Where a revoked project rule is taken out: the project's shared and local files, and the managed
/// settings Claude Code also reads it from, which the daemon never edits.
#[expect(
    clippy::struct_field_names,
    reason = "each field is a folder, named as the other settings reads name the same folders"
)]
pub(crate) struct ClaudeProjectRuleRemoval<'a> {
    /// The working folder whose shared and local settings hold the rule.
    pub(crate) project_folder: &'a ClaudeProjectFolder<'a>,
    /// The administrator's managed settings folder; `None` where the system has none.
    pub(crate) managed_settings_folder: Option<&'a Path>,
    /// The home folder of the place the session runs in.
    pub(crate) home_folder: &'a Path,
}

/// The session's own standing rules, oldest first; none while the approval pipeline has not
/// registered its port. Fails as the port's read fails.
pub(crate) async fn read_claude_session_rules(
    registration: &PortRegistration<Arc<dyn SessionRulePort>>,
    session_id: SessionId,
) -> Result<Vec<ProviderAskRule>, Box<dyn Error + Send + Sync>> {
    match registration.port() {
        Some(port) => port.read_session_rules(session_id).await,
        None => Ok(Vec::new()),
    }
}

/// One session's turn to send its permissions, which only [`hold_claude_permission_sends`] makes;
/// the turn passes when it drops.
pub(crate) struct ClaudePermissionSendTurn {
    session_id: SessionId,
    _hold: KeyHold<'static, SessionId>,
    settings: OnceCell<ClaudeSettingsReply>,
}

/// Takes `session_id`'s turn to send its permissions. Every permissions send of the session runs
/// holding it, from the read of its level and rules in force to Claude Code's answer, so a document
/// composed from an older level or older rules never lands after a newer one.
pub(crate) async fn hold_claude_permission_sends(
    session_id: SessionId,
) -> ClaudePermissionSendTurn {
    ClaudePermissionSendTurn {
        session_id,
        _hold: PERMISSION_SENDS.acquire(session_id).await,
        settings: OnceCell::new(),
    }
}

impl ClaudePermissionSendTurn {
    /// Share this send's settings read between the policy check and the permissions document.
    /// A refused request fails the read.
    pub(crate) async fn settings(
        &self,
        live: &LiveClaudeSession,
    ) -> Result<&ClaudeSettingsReply, ClaudeAddedFoldersError> {
        debug_assert_eq!(self.session_id, live.session_id);
        self.settings
            .get_or_try_init(|| async {
                let answer = live
                    .channel
                    .send_control_request(ClaudeControlRequest::GetSettings {})
                    .await?;
                Ok(ClaudeSettingsReply::read(answer.response.as_deref()))
            })
            .await
    }
}

impl LiveClaudeSession {
    /// The process that reported a change loses its old grants before any read can wait.
    pub(crate) fn suspend_programs(&self) -> Option<ProgramChange> {
        self.spawn_bound_legs
            .command_channel
            .as_ref()?
            .suspend_programs(self.channel.as_ref())
    }

    /// Whether the current permissions document can include app-granted memory folders.
    pub(crate) fn uses_memory_grants(&self) -> bool {
        self.spawn_bound_legs.can_grant_memory()
            && lock(&self.settings)
                .execution_posture
                .as_ref()
                .is_some_and(|posture| posture.permission_level() == PermissionLevel::Sandboxed)
    }
}

impl ClaudeRunStart {
    /// Resend the live session's permissions after a settings or model change. A failure
    /// that may leave an old grant in force requires a fresh launch before the next turn.
    pub(crate) async fn follow_settings_change(
        &self,
        live: &Arc<LiveClaudeSession>,
        turn: &ClaudePermissionSendTurn,
        programs: Option<(ClaudeResourceChange, Option<ProgramChange>)>,
    ) {
        let resent = async {
            if !self.is_live(live) {
                return Ok(());
            }
            let in_force =
                read_claude_session_rules(&self.restarts.ports.session_rules, live.session_id)
                    .await
                    .map_err(DriverError::Internal)?;
            resend_claude_permissions(
                turn,
                live,
                &in_force,
                &ClaudeRulesChange::SettingsChanged,
                live.spawn_bound_legs.path_rules(),
            )
            .await
            .map_err(DriverError::from)
        };
        let resent = resent.await;
        let mut relaunch = resent.is_err() && live.uses_memory_grants();
        if let Some((resources, programs)) = programs {
            // Reuse the permissions send's read. A changed sandbox needs a
            // fresh process. Neither type of server can reuse a failed read.
            let mut retained = resent.is_ok() && self.is_live(live);
            if let Some(programs) = programs {
                retained = retained
                    && live
                        .current_program_settings(turn, StdioHelper::Prefix)
                        .await
                        .is_ok_and(|(sandbox, reply)| {
                            // A successful read can still lack a usable local policy.
                            // Keep native-only access if that remains the case.
                            programs.unchanged(sandbox.resolve(reply).ok().as_ref())
                        });
                if !retained && let Err(error) = programs.retire().await {
                    tracing::warn!(
                        kind = ?error.kind(), "could not confirm protected server retirement"
                    );
                }
            }
            if retained {
                resources.resume();
            } else {
                relaunch = true;
            }
        }
        if relaunch {
            live.launch_held.require_relaunch_before_next_turn();
            self.restarts.start_owed_relaunch(live);
        }
        if let Err(error) = resent {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                live.session_id,
                "a permissions send after the model or settings changed",
                &error,
            );
        }
    }

    /// Settle this revision's dialog and update its grants under the same permission turn.
    /// A settings hook already withdrew the previous grant before its quiet period.
    pub(crate) async fn refresh_memory(
        &self,
        live: &Arc<LiveClaudeSession>,
        read: &ClaudeMemoryRead,
        withdrawn: bool,
    ) -> Option<ClaudeSettingsReport> {
        let turn = hold_claude_permission_sends(live.session_id).await;
        if !matches!(read.has_changed(), Ok(false)) {
            return None;
        }
        if !self.is_live(live) {
            live.inspector_reads
                .keep_memory_answer(live, read, ClaudeMemoryAnswer::unread());
            return None;
        }
        let (report, memory) = match turn.settings(live).await {
            Ok(reply) => {
                ClaudeMemoryAnswer::from_settings(&*live.channel, live.session_id, reply).await
            }
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "a settings read after the model or settings changed",
                    &error,
                );
                (None, ClaudeMemoryAnswer::unread())
            }
        };
        let resend =
            live.uses_memory_grants() && (!withdrawn || memory.grants_for(&live.spawn_bound_legs));
        if !live.inspector_reads.keep_memory_answer(live, read, memory) {
            return None;
        }
        if resend {
            self.follow_settings_change(live, &turn, None).await;
        }
        report
    }
}

/// The live session's whole permissions document at `level` with `writable_roots` and the rules
/// in force, `session_rules`, from the legs its process was started with and the folders the
/// person's own settings add as the process reports them now, which the session's record then
/// shows, every call to the stdio servers `stdio_servers_kept_out` names denied; composed holding
/// the session's turn, `turn`. Fails as the folders cannot be read or the session's own rules fail
/// to compose.
pub(crate) async fn compose_live_claude_permissions(
    turn: &ClaudePermissionSendTurn,
    live: &LiveClaudeSession,
    writable_roots: &[FilesystemPath],
    level: Option<PermissionLevel>,
    stdio_servers_kept_out: &[String],
    session_rules: &[ProviderAskRule],
    path_rules: PathRules,
) -> Result<(ClaudePermissionsDocument, Option<ClaudeControlGuard>), ClaudePermissionsError> {
    let legs = &live.spawn_bound_legs;
    let reply = turn
        .settings(live)
        .await
        .map_err(ClaudePermissionsError::AddedFolders)?;
    let added_folders = read_claude_added_folders(
        reply,
        &ClaudeAddedFolderPlaces::of(
            &legs.working_folders,
            &legs.spawn_environment,
            legs.path_rules(),
        ),
    )
    .map_err(ClaudePermissionsError::AddedFolders)?;
    let grant = if level == Some(PermissionLevel::Sandboxed)
        && legs.can_grant_memory()
        && read_claude_managed_memory(reply) != Some(false)
    {
        live.inspector_reads.memory_grant(live)
    } else {
        None
    };
    let mut permissions = compose_claude_permissions(
        &ClaudePermissionsRequest {
            credential_deny_paths: &legs.credential_deny_paths,
            memory_folders: &legs.file_memory_folders(grant.is_some()),
            working_folders: &legs.working_folders,
            session_rules,
            path_rules,
            background_work: &legs.background_work,
            added_folders: &added_folders,
        },
        writable_roots,
        level,
    )
    .map_err(ClaudePermissionsError::Compose)?;
    for server in stdio_servers_kept_out {
        // Its tools under the prefix Claude Code writes their names with, then its resources.
        permissions.deny.extend(
            CLAUDE_WRITTEN_NAME_FORMS
                .iter()
                .filter(|form| form.kind == WrittenNameKind::ToolServerTool)
                .map(|form| form.write(Some(server), "*")),
        );
        permissions.deny.extend(
            CLAUDE_MCP_RESOURCE_TOOLS
                .iter()
                .map(|tool| format!("{tool}(server:{server})")),
        );
    }
    live.added_folder_reports
        .report(live.session_id, &added_folders)
        .await;
    Ok((permissions, grant))
}

/// Resends the live session's whole permissions document at the level it runs at, with the rules
/// in force, `session_rules`, read holding the session's turn, `turn`, from the process's next
/// call; a rule the person revoked is left out of them, and a launch-held deny it no longer gives
/// is owed a relaunch. Fails when the document cannot be composed or Claude Code refuses it.
pub(crate) async fn resend_claude_permissions(
    turn: &ClaudePermissionSendTurn,
    live: &LiveClaudeSession,
    session_rules: &[ProviderAskRule],
    change: &ClaudeRulesChange<'_>,
    path_rules: PathRules,
) -> Result<(), ClaudePermissionsError> {
    let posture = lock(&live.settings).execution_posture.clone();
    let writable_roots = posture
        .as_ref()
        .map_or_default(ExecutionPosture::writable_roots);
    let level = posture.as_ref().map(ExecutionPosture::permission_level);
    let (permissions, grant) = compose_live_claude_permissions(
        turn,
        live,
        writable_roots,
        level,
        &live.launch_held.stdio_servers_kept_out_in_place(),
        session_rules,
        path_rules,
    )
    .await?;
    live.channel
        .send_control_request_if(
            ClaudeControlRequest::ApplyFlagSettings {
                settings: ClaudeFlagSettings {
                    permissions: Some(permissions.clone()),
                    ..ClaudeFlagSettings::default()
                },
            },
            grant,
            None,
        )
        .await?;
    live.launch_held.record_owed(&permissions, level, change);
    Ok(())
}

/// Hands `live`'s process the rule an answer made, once the answer went: its permissions document
/// is resent with the rules in force, `session_rules`, read holding the session's turn, `turn`,
/// the made rule in place of any with its kind, action and subject. Fails as
/// [`resend_claude_permissions`] does.
pub(crate) async fn keep_claude_rule_in_flag_settings(
    turn: &ClaudePermissionSendTurn,
    live: &LiveClaudeSession,
    rule: &ProviderAskRule,
    session_rules: &[ProviderAskRule],
    path_rules: PathRules,
) -> Result<(), ClaudePermissionsError> {
    let mut standing: Vec<ProviderAskRule> = session_rules
        .iter()
        .filter(|other| {
            other.kind != rule.kind || other.action != rule.action || other.subject != rule.subject
        })
        .cloned()
        .collect();
    standing.push(rule.clone());
    resend_claude_permissions(
        turn,
        live,
        &standing,
        &ClaudeRulesChange::RuleKept,
        path_rules,
    )
    .await
}

/// Writes the project rule an answer made into the local settings of each of the project's
/// working folders, except the session's own file for an allow, which rode the answer for Claude
/// Code to write; a failed write takes the rule back out of the files already written. Fails with
/// the write's failure and any of taking it back.
pub(crate) async fn keep_claude_project_rule(
    rule: &ProviderAskRule,
    folders: &ClaudeProjectRuleFolders<'_>,
    path_rules: PathRules,
) -> Result<(), ClaudePermissionsError> {
    let written_by_answer = (rule.sense == RememberedRuleSense::Allow).then(|| {
        resolve_claude_local_settings_file(folders.own_folder, folders.home_folder, path_rules).path
    });
    write_claude_project_rule(
        folders.project_folders,
        folders.home_folder,
        path_rules,
        rule,
        written_by_answer.as_deref(),
    )
    .await
    .map_err(ClaudePermissionsError::ProjectRuleWrite)
}

/// An explicit revoke takes the rule out of the project's editable files. A server removal
/// checks or edits only the local entry the project answer wrote and fails on an unreadable file.
pub(crate) async fn revoke_claude_project_rule(
    rule: &ProviderAskRule,
    change: RuleFileChange,
    removal: &ClaudeProjectRuleRemoval<'_>,
    path_rules: PathRules,
) -> Result<bool, ClaudePermissionsError> {
    if change != RuleFileChange::Revoke {
        return edit_kept_project_rule(
            removal.project_folder,
            removal.home_folder,
            path_rules,
            rule,
            change,
        )
        .await
        .map_err(ClaudePermissionsError::ProjectRuleRemoval);
    }
    match remove_claude_project_rule(
        std::slice::from_ref(removal.project_folder),
        removal.managed_settings_folder,
        removal.home_folder,
        path_rules,
        rule,
    )
    .await
    {
        Ok(()) | Err(ClaudeRulesError::RuleNotFound) => Ok(false),
        Err(failure) => Err(ClaudePermissionsError::ProjectRuleRemoval(failure)),
    }
}

impl From<ClaudePermissionsError> for DriverError {
    /// Claude Code's refusal or silence keeps its own answer; every other failure is internal.
    fn from(error: ClaudePermissionsError) -> Self {
        match error {
            ClaudePermissionsError::Session(error) => error.into(),
            error @ (ClaudePermissionsError::Compose(_)
            | ClaudePermissionsError::AddedFolders(_)
            | ClaudePermissionsError::ProjectRuleWrite(_)
            | ClaudePermissionsError::ProjectRuleRemoval(_)) => Self::Internal(Box::new(error)),
        }
    }
}
