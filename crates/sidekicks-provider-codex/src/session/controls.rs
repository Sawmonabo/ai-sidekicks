//! The session controls Codex carries on the conversation itself: its permission level, moved
//! from its next turn; Build or Plan as its collaboration mode, sent with the session's model and
//! the session's requested effort; and `Allow once` on a block its reviewer made at Reviewed,
//! which Codex adds to the running turn or the conversation's history. An idle conversation
//! returns its exact target for the driver's follow-up.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::native_helpers::IdleHelperMessage;
use sidekicks_provider::driver::session_control::{
    PermissionCheck, RequestedEffort, SelectedModel, StartingLevel, UpdatePermissionLevelParams,
    UpdateSessionModeParams, conversation_key, permission_level_not_offered,
};
use sidekicks_provider::run::posture::{RunDelivery, compose_execution_posture};

use crate::app_server_protocol::{
    CollaborationMode, THREAD_SETTINGS_UPDATE_METHOD, THREAD_SETTINGS_UPDATED_METHOD,
};
use crate::lifecycle::CodexDriverParts;
use crate::notification_routing::CodexRoutedFrames;
use crate::output_speed::compose_codex_service_tier;
use crate::permission_level::{
    CodexApprovalPolicy, CodexLevelSettings, compose_codex_approval_policy,
    compose_codex_approvals_reviewer, compose_codex_level_settings,
};
use crate::service::hook_listing::HookAdmission;
use crate::session::calls::{CodexSessionTask, call_codex_session};
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::fork::fork_onto_settings;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::CodexSessionSlots;
use crate::session::starting_level::read_allowed_levels;
use crate::session::state::{CodexSessionRecord, LevelFallback};
use crate::thread::settings::{CodexThreadSettingsUpdateParams, compose_codex_level_config};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

mod approval;

// The native settings event names the affected thread.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsUpdatedFrame {
    thread_id: Option<String>,
    thread_settings: Option<EffortSettings>,
}

#[derive(Deserialize)]
struct EffortSettings {
    model: String,
    // Only an explicit null clears the reading. Ignore incomplete events.
    #[serde(deserialize_with = "crate::thread::view::read_applied_effort")]
    effort: RequestedEffort,
}

/// Sends `Allow once` on the blocks Codex's reviewer made.
pub(crate) struct CodexSessionControls {
    slots: Arc<CodexSessionSlots>,
}

/// A resting helper must pass admission before the native approval can be sent.
pub(crate) struct PendingApproval {
    /// The helper's original run.
    pub(crate) denied: RunId,
    bind_recipient: Arc<dyn Fn(u64) + Send + Sync>,
    receipt: Arc<std::sync::Mutex<ApprovalReceipt>>,
}

enum ApprovalReceipt {
    Unsent,
    Unanswered,
    Accepted,
}

/// An idle conversation and the action the person selected.
pub(crate) struct IdleApproval {
    /// Only native helpers defer the approval until child admission.
    pub(crate) pending: Option<PendingApproval>,
    /// The exact conversation that owns this action.
    pub(crate) conversation: IdleConversation,
    /// The approved action, in Codex's own assessment event.
    pub(crate) event: Value,
}

/// The input selected for one direct start. Peer messages have no path to
/// the reviewer's approval request or the lead's opening.
pub(crate) enum IdleHelperInput {
    /// The action to send only after the helper's own run passes admission.
    Approved(String, PendingApproval, Value),
    /// A direct discussion with the helper that last ran on this thread.
    Discussion(RunId, IdleHelperMessage),
}

/// The session task, connection and exact turn observed when selecting a recipient.
pub(crate) struct IdleConversation {
    /// The session holding the conversation.
    pub(crate) session_id: SessionId,
    /// The original session task.
    pub(crate) inbound: CodexSessionInboundSender,
    /// The helper's original parent.
    pub(crate) parent_run_id: Option<RunId>,
    /// A later turn can have started and ended before dispatch.
    pub(crate) last_turn_id: Option<String>,
    /// Original permission level and roots.
    pub(crate) posture: ExecutionPosture,
    /// Original login and hook settings.
    pub(crate) hook_admission: Arc<HookAdmission>,
    /// The selected conversation, which may be a helper.
    pub(crate) thread_id: String,
    /// Original lead.
    pub(crate) root_thread_id: String,
    /// Original payer.
    pub(crate) provider_account_id: ProviderAccountId,
    /// Only this connection can receive the follow-up.
    pub(crate) connection: Arc<CodexAppServerConnection>,
}

impl IdleConversation {
    /// Use the same actor and carrier check for both direct inputs.
    pub(crate) async fn start_helper(self, input: IdleHelperInput) -> Result<(), CodexError> {
        let inbound = self.inbound.clone();
        call_codex_session(&inbound, |reply| {
            crate::session::inbound::CodexSessionCall::ContinueHelper {
                target: Box::new(self),
                input,
                reply,
            }
        })
        .await?
    }
}

/// Apply only the defaults the next operation needs. Native reviews inherit
/// these settings and cannot supply their own effort or service tier.
pub(crate) async fn update_codex_turn_defaults(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    collaboration_mode: Option<CollaborationMode>,
    level: Option<PermissionLevel>,
    speed: Option<&str>,
) -> Result<(), CodexError> {
    connection
        .request(
            THREAD_SETTINGS_UPDATE_METHOD,
            &CodexThreadSettingsUpdateParams {
                thread_id: thread_id.to_owned(),
                environments: None,
                collaboration_mode,
                model: None,
                permissions: None,
                approval_policy: None,
                approvals_reviewer: level
                    .map(|level| compose_codex_approvals_reviewer(level).into()),
                service_tier: compose_codex_service_tier(speed),
            },
        )
        .await?;
    Ok(())
}

impl CodexSessionRecord {
    /// The level Codex reports for this conversation, including a managed profile fallback.
    pub(crate) fn effective_level(&self) -> PermissionLevel {
        self.fallback_level
            .map_or(self.thread_settings.level, |fallback| fallback.level)
    }

    /// A temporary downgrade can outlive the process that made it. The installed
    /// configuration and any provider fallback decide what a turn actually inherits.
    pub(crate) fn running_posture(&self) -> ExecutionPosture {
        let level = self.effective_level();
        if self.execution_posture.permission_level() == level {
            self.execution_posture.clone()
        } else {
            compose_execution_posture(level, None)
        }
    }

    /// Apply a late loss of automatic review before dispatch. A retained agent
    /// keeps its request even across the ensuing configuration fork. Fails if
    /// the service cannot install the manual reviewer.
    pub(crate) async fn require_manual_review(
        &mut self,
        config_forks: &Arc<CodexConfigForks>,
    ) -> Result<(), CodexError> {
        let requested = self
            .thread_settings
            .agent
            .as_ref()
            .map(|_| self.execution_posture.clone());
        let params = UpdatePermissionLevelParams {
            session_id: self.session_id,
            execution_posture: compose_execution_posture(PermissionLevel::Ask, None),
            is_provider_reported: false,
            check: None,
        };
        move_codex_level_in_place(self, config_forks, &params).await?;
        if let Some(requested) = requested {
            self.execution_posture = requested;
        }
        self.fallback_level = Some(LevelFallback {
            level: PermissionLevel::Ask,
            needs_follow: true,
        });
        Ok(())
    }

    /// The approval policy a new turn inherits, including a managed profile fallback.
    pub(crate) fn approval_policy(&self) -> CodexApprovalPolicy {
        compose_codex_approval_policy(self.effective_level())
    }

    // These settings take effect only on a new conversation.
    fn changes_level_config(&self, next: PermissionLevel) -> bool {
        let settings = &self.thread_settings;
        next != settings.level
            && compose_codex_level_config(settings.level, &settings.profile_folders)
                != compose_codex_level_config(next, &settings.profile_folders)
    }

    /// Leaving requested or reported full access requires new profile names.
    pub(super) fn leaves_full_access(&self, next: PermissionLevel) -> bool {
        next != PermissionLevel::Yolo
            && (self.thread_settings.level == PermissionLevel::Yolo
                || self.effective_level() == PermissionLevel::Yolo)
    }

    /// Move Plan or Build on the checked model. Skip a send only while a
    /// replacement will receive the settings at resume. Fails on stale authority
    /// or if Codex refuses the paired reviewer and model.
    pub(crate) async fn move_session_mode(
        &mut self,
        params: &UpdateSessionModeParams,
    ) -> Result<(), CodexError> {
        let selected = params
            .check
            .as_ref()
            .filter(|_| !params.is_provider_reported)
            .and_then(PermissionCheck::selected_settings);
        let level = self.effective_level();
        if let Some(check) = &params.check {
            self.verify_permission(check, params.is_provider_reported)
                .await?;
            if !params.is_provider_reported && !check.matches_level(level) {
                return Err(CodexError::Driver(PermissionCheck::expired().into()));
            }
        }
        if !self.service.is_coming_back() {
            let connection = self.service.connection()?;
            let _payer = self
                .service
                .hold_payer(&self.provider_account_id, &connection)?;
            update_codex_turn_defaults(
                &connection,
                &self.thread_id,
                Some(
                    self.thread_settings
                        .collaboration_mode(params.mode, selected),
                ),
                Some(level),
                None,
            )
            .await
            .map_err(|error| {
                error.refused_as(RefusalCode::SessionModeNotOffered, "Codex refused the mode")
            })?;
        }
        self.session_mode = params.mode;
        if let Some(choice) = selected {
            self.accept_selection(choice);
        }
        Ok(())
    }

    /// Check the stored selection at the actual settings call. A rollback may
    /// restore a different model only on the process that accepted the move.
    async fn verify_permission(
        &self,
        check: &PermissionCheck,
        reported: bool,
    ) -> Result<(), CodexError> {
        let current = &self.thread_settings.model;
        let model = if reported || check.rolling_back() {
            current.as_str()
        } else {
            check
                .selected_settings()
                .map_or(current.as_str(), |choice| choice.model.as_str())
        };
        check
            .verify(&self.provider_account_id, model)
            .await
            .map_err(CodexError::Driver)?;
        check
            .verify_report(
                self.service.process_identity(),
                self.fallback_level
                    .map(|fallback| (Some(fallback.level), self.session_mode)),
                (Some(self.effective_level()), self.session_mode),
            )
            .map_err(CodexError::Driver)
    }

    /// Once a move settles, a resume or rewind must use the whole selection even
    /// if the current conversation still needs a fork to install its window.
    pub(crate) fn accept_selection(&mut self, selected: &SelectedModel) {
        let settings = &mut self.thread_settings;
        self.is_config_fork_owed |=
            settings.needs_model_fork(&selected.model, selected.larger_window);
        self.model_for_config_fork = None;
        settings.select_model(selected);
    }
}

// Only an actual permission move may install the checked model. A report always
// describes the model that already runs in this process.
fn review_destination(params: &UpdatePermissionLevelParams) -> Option<&PermissionCheck> {
    params
        .check
        .as_ref()
        .filter(|check| !params.is_provider_reported && check.selected_settings().is_some())
}

impl CodexCall<'_> {
    // Check whether a retained thread still has the requested memory settings.
    // A required fork reads the actual switch and policies again before loading notes.
    // Fails if the payer, checkout or settings could not be confirmed.
    async fn agent_memory_changed(
        self,
        record: &CodexSessionRecord,
        services: &crate::service::registry::CodexServiceRegistry,
    ) -> Result<bool, CodexError> {
        let settings = &record.thread_settings;
        if settings.agent.is_none() {
            return Err(CodexError::Driver(
                session_process_unavailable(record.session_id).into(),
            ));
        }
        let choice = self.current_memory(settings, record.session_id).await?;
        if choice != settings.auto_memory {
            return Ok(true);
        }
        if choice == Some(false) {
            return Ok(settings.project_notes().is_some());
        }
        let (allowed, project) = self.note_access(services, settings).await?;
        Ok(allowed != settings.memory_restriction.is_none()
            || project != settings.project_notes().is_some())
    }
}

/// Admit one retained agent on the new run's model and posture. When any setting
/// needs a fork, send the complete selection there before changing the live record.
/// A refused fork leaves the previous grants and pending work in place.
pub(crate) async fn prepare_codex_agent(
    task: &mut CodexSessionTask<'_>,
    parts: &CodexDriverParts,
    call: CodexCall<'_>,
    selected: &SelectedModel,
    requested: ExecutionPosture,
) -> Result<CodexRoutedFrames, CodexError> {
    let record = &mut *task.record;
    let settings = &record.thread_settings;
    let mut posture = &requested;
    let manual;
    let mut level = requested.permission_level();
    let running = record.running_posture();
    let changes_model = settings.model != selected.model;
    let needs_fork = record.is_config_fork_owed
        || settings.needs_model_fork(&selected.model, selected.larger_window)
        || record.leaves_full_access(level)
        || call
            .agent_memory_changed(record, &parts.calls.forks.services)
            .await?;
    // Automatic review can disappear while an agent is idle. Check the selected
    // model before handing even an otherwise unchanged route to the binding writer.
    if level == PermissionLevel::Reviewed
        || (level == PermissionLevel::Ask
            && (running != requested || settings.level != level || changes_model || needs_fork))
    {
        call.check()?;
        let allowed = read_allowed_levels(
            call.connection,
            Some(&settings.working_directory),
            Some(&selected.model),
            Some(&record.thread_id),
        )
        .await?;
        if !allowed.contains(&level) {
            manual = compose_execution_posture(PermissionLevel::Ask, None);
            if !allowed.contains(&PermissionLevel::Ask)
                || !RunDelivery::is_manual_fallback(&requested, &manual)
            {
                return Err(CodexError::Driver(
                    permission_level_not_offered(level).into(),
                ));
            }
            posture = &manual;
            level = PermissionLevel::Ask;
        }
    }
    call.check()?;
    let routed = if needs_fork || record.changes_level_config(level) {
        let binding = record.binding_id.clone();
        let routed = fork_onto_settings(
            task,
            &parts.calls.forks,
            None,
            binding,
            level,
            None,
            Some(selected),
        )
        .await?;
        task.record.is_config_fork_owed = false;
        routed
    } else {
        if &running != posture || settings.level != level {
            let params = UpdatePermissionLevelParams {
                session_id: record.session_id,
                execution_posture: posture.clone(),
                is_provider_reported: false,
                check: None,
            };
            move_codex_level_in_place(record, &parts.config_forks, &params).await?;
        }
        CodexRoutedFrames::default()
    };
    // Keep the request distinct from the installed connector and profile defaults.
    // Returning from a temporary Ask to Reviewed needs a fork back onto those defaults.
    task.record.execution_posture = requested;
    Ok(routed)
}

/// Changes the level from the next turn. Leaving full access waits for an idle conversation and
/// a confirmed fork under fresh names, with the old binding and level retained on failure.
pub(crate) async fn move_codex_permission_level(
    task: &mut CodexSessionTask<'_>,
    parts: &CodexDriverParts,
    params: &UpdatePermissionLevelParams,
) -> Result<CodexRoutedFrames, CodexError> {
    let mut level = params.execution_posture.permission_level();
    let record = &mut *task.record;
    let previous = record.effective_level();
    let destination = review_destination(params);
    let model_default = destination.is_some_and(PermissionCheck::applies_model_default);
    let adjusted;
    let mut model_only = destination.is_some_and(PermissionCheck::model_only);
    let model = destination
        .and_then(PermissionCheck::selected_settings)
        .map_or(&record.thread_settings.model, |choice| &choice.model);
    // A level move can wait for another turn or a service replacement. The thread's
    // own serving connection must still allow the requested level at dispatch.
    let _payer = if !params.is_provider_reported
        && !model_only
        && (model_default
            || matches!(
                level,
                PermissionLevel::Reviewed | PermissionLevel::Sandboxed
            )
            || (level == PermissionLevel::Ask
                && record.effective_level() != PermissionLevel::Reviewed
                && !record.service.is_coming_back()))
    {
        let refuse = || CodexError::Driver(permission_level_not_offered(level).into());
        if record.service.is_coming_back() {
            return Err(refuse());
        }
        let connection = record.service.connection()?;
        let payer = record
            .service
            .hold_payer(&record.provider_account_id, &connection)?;
        let allowed = read_allowed_levels(
            &connection,
            Some(&record.thread_settings.working_directory),
            Some(model),
            Some(&record.thread_id),
        )
        .await?;
        if model_default {
            let offered = StartingLevel::nearest_allowed(PermissionLevel::Reviewed, |candidate| {
                allowed.contains(&candidate)
            });
            if matches!(offered, PermissionLevel::Ask | PermissionLevel::Reviewed) {
                level = offered;
            } else {
                model_only = true;
            }
        } else if !allowed.contains(&level) {
            return Err(refuse());
        }
        if level == PermissionLevel::Sandboxed {
            record
                .service
                .sandbox_readiness(&record.provider_account_id)
                .await
                .check()
                .map_err(|error| CodexError::Driver(error.into()))?;
        }
        Some(payer)
    } else {
        None
    };
    let params = if level == params.execution_posture.permission_level() {
        params
    } else {
        adjusted = UpdatePermissionLevelParams {
            execution_posture: compose_execution_posture(level, None),
            ..params.clone()
        };
        &adjusted
    };
    if let Some(check) = &params.check {
        record
            .verify_permission(check, params.is_provider_reported)
            .await?;
        if destination.is_some() && !check.rolling_back() && !record.service.is_coming_back() {
            let process = record
                .service
                .process_identity()
                .ok_or_else(|| CodexError::Driver(PermissionCheck::expired().into()))?;
            check.remember_model(process, record.thread_settings.selected_model());
        }
    }
    if model_only
        && let Some(check) = destination
        && let Some(choice) = check.selected_settings()
    {
        let connection = record.service.connection()?;
        let _hold = record
            .service
            .hold_payer(&record.provider_account_id, &connection)?;
        let mode = record
            .thread_settings
            .collaboration_mode(record.session_mode, Some(choice));
        update_codex_selection(&connection, &record.thread_id, Some(mode), None).await?;
        record.accept_selection(choice);
        check.confirm_selection(previous, None, None);
        return Ok(CodexRoutedFrames::default());
    }
    if !params.is_provider_reported && record.leaves_full_access(level) {
        // A settings update would select a name the project could have written while at YOLO.
        if record.is_turn_in_flight(None) {
            return Err(CodexError::SessionTurnInFlight {
                session_id: record.session_id,
            });
        }
        let binding = record.binding_id.clone();
        let routed = fork_onto_settings(
            task,
            &parts.calls.forks,
            None,
            binding,
            level,
            destination,
            None,
        )
        .await
        .map_err(|error| {
            error.refused_as(
                RefusalCode::SessionPermissionLevelNotOffered,
                "Codex refused the permission level",
            )
        })?;
        let effective = task.record.effective_level();
        if let Some(check) = destination {
            let replacement = task
                .record
                .binding_id
                .as_ref()
                .map(|_| conversation_key(&task.record.thread_id));
            check.confirm_selection(previous, Some(effective), replacement);
        }
        task.record.execution_posture = if effective == level {
            params.execution_posture.clone()
        } else {
            compose_execution_posture(effective, None)
        };
        task.record.is_config_fork_owed = false;
        return Ok(routed);
    }
    let moved = move_codex_level_in_place(record, &parts.config_forks, params).await;
    if moved.is_err()
        && let Some(selected) = destination
            .filter(|check| check.rolling_back())
            .and_then(PermissionCheck::selected_settings)
    {
        // Never resume the uncommitted grant after a rejected rollback. The old
        // conversation cannot take another turn until the safety fork succeeds.
        record.accept_selection(selected);
        record.thread_settings.level = level;
        record.fallback_level = None;
        record.execution_posture = params.execution_posture.clone();
        parts.config_forks.owe(record);
    }
    moved?;
    if let Some(check) = destination
        && !record.service.is_coming_back()
    {
        check.confirm_selection(previous, Some(record.effective_level()), None);
    }
    Ok(CodexRoutedFrames::default())
}

/// Apply a move after the actor checked authority and ruled out a full-access fork.
/// Fails if the active service cannot apply it.
async fn move_codex_level_in_place(
    record: &mut CodexSessionRecord,
    config_forks: &Arc<CodexConfigForks>,
    params: &UpdatePermissionLevelParams,
) -> Result<(), CodexError> {
    let level = params.execution_posture.permission_level();
    let folders = &record.thread_settings.profile_folders;
    let posture = compose_codex_level_settings(level, folders);
    let config_changed = record.changes_level_config(level);
    let is_coming_back = record.service.is_coming_back();
    let model_default =
        review_destination(params).is_some_and(PermissionCheck::applies_model_default);
    if !is_coming_back && !params.is_provider_reported {
        let destination = review_destination(params).and_then(PermissionCheck::selected_settings);
        let collaboration_mode = destination
            .filter(|choice| model_default || record.thread_settings.changes_mode_settings(choice))
            .map(|choice| {
                record
                    .thread_settings
                    .collaboration_mode(record.session_mode, Some(choice))
            });
        let connection = record.service.connection()?;
        let _payer = record
            .service
            .hold_payer(&record.provider_account_id, &connection)?;
        record.permission_profiles.note_asked(&posture.permissions);
        update_codex_selection(
            &connection,
            &record.thread_id,
            collaboration_mode,
            Some(posture),
        )
        .await?;
        if let Some(selected) = destination {
            record.accept_selection(selected);
        }
    }
    // A resume after a crash sends the level the record holds, and a turn the daemon starts runs
    // at its posture. A move made settles a fallback: the daemon stored it, or the person chose
    // another level.
    record.thread_settings.level = level;
    record.fallback_level = None;
    record.execution_posture = params.execution_posture.clone();
    if config_changed {
        // Keep the checked handle stable until the model's guarded write settles.
        // The next turn must install the new connector defaults before dispatch.
        if is_coming_back || model_default {
            record.is_config_fork_owed = true;
        } else {
            config_forks.owe(record);
        }
    }
    Ok(())
}

/// Commit a model, its collaboration mode and the allowed permission settings in one
/// request. Omit the entire permission tuple when managed policy allows neither reviewer.
/// Fails if the serving connection rejects the change.
pub(super) async fn update_codex_selection(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    collaboration_mode: Option<CollaborationMode>,
    posture: Option<CodexLevelSettings>,
) -> Result<(), CodexError> {
    connection
        .request(
            THREAD_SETTINGS_UPDATE_METHOD,
            &CodexThreadSettingsUpdateParams {
                thread_id: thread_id.to_owned(),
                environments: None,
                model: collaboration_mode
                    .as_ref()
                    .map(|mode| mode.settings.model.clone()),
                collaboration_mode,
                approval_policy: posture
                    .as_ref()
                    .map(|settings| settings.approval_policy.into()),
                approvals_reviewer: posture
                    .as_ref()
                    .map(|settings| settings.approvals_reviewer.into()),
                permissions: posture.map(|settings| settings.permissions),
                service_tier: None,
            },
        )
        .await
        .map_err(|error| {
            error.refused_as(
                RefusalCode::SessionPermissionLevelNotOffered,
                "Codex refused the permission level",
            )
        })?;
    Ok(())
}

/// Keeps the reasoning effort a `thread/settings/updated` of the session's own conversation names,
/// including an explicit model default, so a mode move sends it back.
pub(crate) fn observe_codex_reasoning_effort(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) {
    if method != THREAD_SETTINGS_UPDATED_METHOD {
        return;
    }
    let Some(updated) = read_codex_object::<SettingsUpdatedFrame>(params.get()) else {
        return;
    };
    if updated.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return;
    }
    let Some(settings) = updated
        .thread_settings
        .filter(|settings| settings.model == record.thread_settings.model)
    else {
        return;
    };
    record.thread_settings.applied_effort = Some(settings.effort);
}

impl CodexSessionControls {
    /// Controls reaching each session through `slots`.
    pub(crate) fn new(slots: Arc<CodexSessionSlots>) -> Self {
        Self { slots }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use serde_json::value::RawValue;
    use sidekicks_provider::driver::run_control::OverrideDenialParams;
    use sidekicks_provider::driver::test_registry::new_run_id;

    use super::CodexSessionControls;
    use crate::session::test_fixture::messages::{
        answer_loaded_servers_reads, answer_personal_permissions_reads, fork_reply,
    };
    use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

    // Kills: the resume dropped, which Codex answers with "thread not found"; the resume sent with
    // no `config`, which loads the conversation under the home's own memory settings; and `Allow
    // once` on the session's idle conversation opened as a run waiting for a turn Codex never
    // starts, since Codex records the approval there with no new turn.
    #[tokio::test]
    async fn allow_once_reaches_the_blocked_conversation_and_starts_no_turn() {
        let mut session = TestCodexSession::start().await;
        session.task.record.thread_settings.auto_memory = Some(true);
        let controls = CodexSessionControls::new(Arc::clone(&session.slots));
        let denial = json!({
            "threadId": "thread-left",
            "event": {
                "turn_id": "turn-3",
                "status": "denied",
                "action": {"type": "command", "command": "rm -rf build"},
            }
        });
        let allow = controls.override_denial(OverrideDenialParams {
            bind_recipient: Arc::new(|_| {}),
            session_id: session.task.record.session_id,
            run_id: new_run_id(),
            account_pin: Some(session.task.record.provider_account_id.clone()),
            resume_handle: Some(TEST_THREAD.to_owned()),
            independent: None,
            helper_parent: Some(new_run_id()),
            provider_denial: RawValue::from_string(denial.to_string()).expect("the denial is JSON"),
        });
        let task = &mut session.task;
        let script = &mut session.scripted.script;
        let flow = async {
            let read = script.next_sent().await;
            assert_eq!(read["method"], "thread/read");
            script.answer(
                &read,
                &json!({"thread":{
                    "id":"thread-left",
                    "source":{"subAgent":{"thread_spawn":{"parent_thread_id":TEST_THREAD}}}
                }}),
            );
            answer_personal_permissions_reads(script).await;
            answer_loaded_servers_reads(script).await;
            let goal = script.next_sent().await;
            assert_eq!(goal["method"], "thread/goal/get");
            script.answer(&goal, &json!({"goal": null}));
            let resumed = script.next_sent().await;
            assert_eq!(
                resumed["method"], "thread/resume",
                "the conversation is loaded first"
            );
            assert_eq!(resumed["params"]["threadId"], "thread-left");
            let config = &resumed["params"]["config"];
            assert_eq!(config["memories.use_memories"], true);
            assert_eq!(config["memories.generate_memories"], true);
            assert_eq!(config["features.memories"], true);
            assert_eq!(
                config["default_permissions"],
                resumed["params"]["permissions"]
            );
            let cwd = resumed["params"]["cwd"]
                .as_str()
                .expect("the session folder");
            assert_eq!(config["projects"][cwd]["trust_level"], "trusted");
            script.answer(
                &resumed,
                &json!({"thread": {"id": "thread-left", "sessionId": "codex-session"}}),
            );
            let selected = script.next_sent().await;
            assert_eq!(selected["method"], "thread/settings/update");
            script.answer(&selected, &json!({}));
            let read = script.next_sent().await;
            assert_eq!(read["method"], "thread/read");
            script.answer(&read, &fork_reply("thread-left", &selected));
        };
        let (allowed, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(task.drive(allow), flow) }),
        )
        .await
        .expect("the approval settles");
        let deferred = allowed
            .expect("the helper reopens")
            .expect("the helper needs its own turn");
        let pending = deferred
            .pending
            .expect("the approval waits for helper admission");
        let send = pending.send(&deferred.conversation, &task.record.service, deferred.event);
        let service = async {
            let approved = script.next_sent().await;
            assert_eq!(approved["method"], "thread/approveGuardianDeniedAction");
            assert_eq!(approved["params"]["threadId"], "thread-left");
            assert_eq!(
                approved["params"]["event"], denial["event"],
                "the stored block goes as sent"
            );
            script.answer(&approved, &json!({}));
        };
        let (sent, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(send, service) }),
        )
        .await
        .expect("the approval settles");
        sent.expect("Codex takes the approval");

        let idle_denial = json!({
            "threadId": TEST_THREAD,
            "event": {
                "turn_id": "turn-4",
                "status": "denied",
                "action": denial["event"]["action"],
            }
        });
        let allow_idle = controls.override_denial(OverrideDenialParams {
            bind_recipient: Arc::new(|_| {}),
            session_id: session.task.record.session_id,
            run_id: new_run_id(),
            account_pin: Some(session.task.record.provider_account_id.clone()),
            resume_handle: Some(TEST_THREAD.to_owned()),
            independent: None,
            helper_parent: None,
            provider_denial: RawValue::from_string(idle_denial.to_string())
                .expect("the denial is JSON"),
        });
        let script = &mut session.scripted.script;
        let service = async {
            let approved = script.next_sent().await;
            assert_eq!(approved["method"], "thread/approveGuardianDeniedAction");
            assert_eq!(approved["params"]["threadId"], TEST_THREAD);
            script.answer(&approved, &json!({}));
        };
        let (allowed_idle, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(session.task.drive(allow_idle), service) }),
        )
        .await
        .expect("the approval on the idle conversation answers at once, waiting for no turn");
        let _follow_up = allowed_idle.expect("Codex records the approval on the idle conversation");
    }
}
