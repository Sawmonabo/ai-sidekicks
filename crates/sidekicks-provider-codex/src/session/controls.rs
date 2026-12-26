//! The session controls Codex carries on the conversation itself: its permission level, moved
//! from its next turn; Build or Plan as its collaboration mode, sent with the session's model and
//! the session's requested effort; and `Allow once` on a block its reviewer made at Reviewed,
//! which starts no turn: Codex adds the approval to the turn running on the conversation or, with
//! none running, to the conversation's history.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::run_control::OverrideDenialParams;
use sidekicks_provider::driver::session_control::{
    PermissionCheck, RequestedEffort, SelectedModel, UpdatePermissionLevelParams,
    UpdateSessionModeParams, permission_level_not_offered,
};
use sidekicks_provider::run::posture::{RunDelivery, compose_execution_posture};

use crate::app_server_protocol::{
    CollaborationMode, THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD, THREAD_SETTINGS_UPDATE_METHOD,
    THREAD_SETTINGS_UPDATED_METHOD, ThreadApproveGuardianDeniedActionParams,
};
use crate::lifecycle::CodexDriverParts;
use crate::notification_routing::CodexRoutedFrames;
use crate::output_speed::compose_codex_service_tier;
use crate::permission_level::{
    CodexApprovalPolicy, compose_codex_approval_policy, compose_codex_approvals_reviewer,
    compose_codex_level_settings,
};
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::{
    CodexSessionReading, CodexSessionTask, call_codex_session, wait_for_codex_turns,
};
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::fork::fork_onto_settings;
use crate::session::inbound::{CodexHelperReopen, CodexSessionCall, CodexSessionInboundSender};
use crate::session::slots::CodexSessionSlots;
use crate::session::starting_level::read_allowed_levels;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::{
    CodexThreadSettingsUpdateParams, compose_codex_collaboration_mode, compose_codex_level_config,
};
use crate::thread::view::request_thread_reading;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, read_codex_object,
};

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

/// Moves the conversation `thread_id` to `mode` from its next turn, as Codex's own collaboration
/// mode on `model` at `reasoning_effort`, with the mode's built-in instructions; the level and its
/// profile stay as they are. Fails as the request fails.
pub(crate) async fn update_codex_session_mode(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    mode: SessionMode,
    model: &str,
    reasoning_effort: Option<&str>,
    level: PermissionLevel,
) -> Result<(), CodexError> {
    let collaboration = compose_codex_collaboration_mode(mode, model.to_owned(), reasoning_effort);
    update_codex_turn_defaults(
        connection,
        thread_id,
        Some(collaboration),
        Some(level),
        None,
    )
    .await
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
        self.fallback_level.unwrap_or(self.thread_settings.level)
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
        self.fallback_level = Some(PermissionLevel::Ask);
        self.is_fallback_level_owed = true;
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
                || self.fallback_level == Some(PermissionLevel::Yolo))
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
            let model = selected.map_or(&self.thread_settings.model, |choice| &choice.model);
            let connection = self.service.connection()?;
            let _payer = self
                .service
                .hold_payer(&self.provider_account_id, &connection)?;
            update_codex_session_mode(
                &connection,
                &self.thread_id,
                params.mode,
                model,
                self.thread_settings.mode_effort(selected),
                level,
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
                    .map(|level| (Some(level), self.session_mode)),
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
    mut params: UpdatePermissionLevelParams,
) -> Result<CodexRoutedFrames, CodexError> {
    let record = &mut *task.record;
    let settings = &record.thread_settings;
    let requested = params.execution_posture.clone();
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
        )
        .await?;
        if !allowed.contains(&level) {
            let manual = compose_execution_posture(PermissionLevel::Ask, None);
            if !allowed.contains(&PermissionLevel::Ask)
                || !RunDelivery::is_manual_fallback(&requested, &manual)
            {
                return Err(CodexError::Driver(
                    permission_level_not_offered(level).into(),
                ));
            }
            params.execution_posture = manual;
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
        if running != params.execution_posture || settings.level != level {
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
    let level = params.execution_posture.permission_level();
    let record = &mut *task.record;
    let destination = review_destination(params);
    let model = destination
        .and_then(PermissionCheck::selected_settings)
        .map_or(&record.thread_settings.model, |choice| &choice.model);
    // A level move can wait for another turn or a service replacement. The thread's
    // own serving connection must still allow automatic review at dispatch.
    let _payer = if !params.is_provider_reported
        && (level == PermissionLevel::Reviewed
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
        )
        .await?;
        if !allowed.contains(&level) {
            return Err(refuse());
        }
        Some(payer)
    } else {
        None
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
        task.record.execution_posture = params.execution_posture.clone();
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
        record.is_fallback_level_owed = false;
        record.execution_posture = params.execution_posture.clone();
        parts.config_forks.owe(record);
    }
    moved?;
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
    if !is_coming_back && !params.is_provider_reported {
        let destination = review_destination(params).and_then(PermissionCheck::selected_settings);
        let next = destination.filter(|choice| {
            choice.model != record.thread_settings.model
                || choice.effort != record.thread_settings.effort
        });
        let collaboration_mode = next.map(|choice| {
            compose_codex_collaboration_mode(
                record.session_mode,
                choice.model.clone(),
                record.thread_settings.mode_effort(Some(choice)),
            )
        });
        let connection = record.service.connection()?;
        let _payer = record
            .service
            .hold_payer(&record.provider_account_id, &connection)?;
        record.permission_profiles.note_asked(&posture.permissions);
        connection
            .request(
                THREAD_SETTINGS_UPDATE_METHOD,
                &CodexThreadSettingsUpdateParams {
                    thread_id: record.thread_id.clone(),
                    environments: None,
                    collaboration_mode,
                    permissions: Some(posture.permissions),
                    approval_policy: Some(posture.approval_policy.into()),
                    approvals_reviewer: Some(posture.approvals_reviewer.into()),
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
        if let Some(selected) = destination {
            record.accept_selection(selected);
        }
    }
    // A resume after a crash sends the level the record holds, and a turn the daemon starts runs
    // at its posture. A move made settles a fallback: the daemon stored it, or the person chose
    // another level.
    record.thread_settings.level = level;
    record.fallback_level = None;
    record.is_fallback_level_owed = false;
    record.execution_posture = params.execution_posture.clone();
    if config_changed {
        if is_coming_back {
            record.is_config_fork_owed = true;
        } else {
            config_forks.owe(record);
        }
    }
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

    /// Sends `Allow once` for a block Codex's reviewer made, with the review Codex sent as the
    /// block, on the conversation it was made in, which Codex adds to the turn running there or,
    /// with none, to the conversation's history, starting no turn. A conversation the service has
    /// not loaded is resumed first. On the session's own conversation a turn the daemon is stopping
    /// is waited out first, within the request deadline, past which this fails with
    /// `CodexError::SessionTurnInFlight`, nothing sent. Fails as the requests fail.
    pub(crate) async fn override_denial(
        &self,
        params: OverrideDenialParams,
    ) -> Result<(), CodexError> {
        let event: Value = serde_json::from_str(params.provider_denial.get()).map_err(|error| {
            CodexError::Transport {
                detail: "The stored reviewer block does not read as JSON.".to_owned(),
                cause: Some(Box::new(error)),
            }
        })?;
        let session_id = params.session_id;
        let inbound = self.slots.require_live(session_id)?;
        let denial_thread_id = event
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|thread_id| !thread_id.is_empty())
            .map(str::to_owned);
        let read_session = |thread_id: Option<String>| {
            call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id,
                reply,
            })
        };
        let mut reading = read_session(denial_thread_id.clone()).await?;
        let thread_id = denial_thread_id.unwrap_or_else(|| reading.thread_id.clone());
        if thread_id == reading.thread_id {
            // Sent into a turn the daemon is stopping, the approval would go with the input that
            // turn drops as it ends.
            let has_stopped = wait_for_codex_turns(
                &inbound,
                CodexTurnWait::StoppedTurns,
                Some(&CodexTurnEndDeadline::for_request()),
            )
            .await?;
            if !has_stopped {
                return Err(CodexError::SessionTurnInFlight { session_id });
            }
            reading = read_session(Some(thread_id.clone())).await?;
        }
        let is_helper = thread_id != reading.thread_id;
        let sent = send_approval(reading, thread_id.clone(), event, &inbound).await;
        // A helper Codex no longer holds is let go whole on its session; a session that ended
        // meanwhile let it go with everything else, and the approval's own failure is the answer.
        if is_helper
            && let Err(error) = &sent
            && error.is_thread_not_found()
            && let Err(let_go_error) =
                call_codex_session(&inbound, |reply| CodexSessionCall::LetGoHelper {
                    helper_thread_id: thread_id,
                    reply,
                })
                .await
        {
            tracing::debug!(
                %session_id,
                error = &let_go_error as &(dyn std::error::Error + 'static),
                "a helper codex no longer holds went with its ended session"
            );
        }
        sent
    }
}

// An old block may name a previous lead. Only reopen a native child whose
// ancestry reaches the current conversation, including through nested helpers.
async fn send_approval(
    reading: CodexSessionReading,
    thread_id: String,
    event: Value,
    inbound: &CodexSessionInboundSender,
) -> Result<(), CodexError> {
    let connection = reading.connection?;
    let service = reading.service;
    let call = CodexCall::new(&service, &reading.provider_account_id, &connection)?;
    let changed = || CodexError::Transport {
        detail: "This approval does not belong to the open conversation.".to_owned(),
        cause: None,
    };
    if !reading.is_thread_loaded {
        let payer = call.hold()?;
        let mut seen = HashSet::new();
        let mut current = thread_id.clone();
        tokio::time::timeout(CODEX_REQUEST_TIMEOUT, async {
            while current != reading.thread_id {
                if !seen.insert(current.clone()) {
                    return Err(changed());
                }
                current = request_thread_reading(&connection, &current, CODEX_REQUEST_TIMEOUT)
                    .await?
                    .filter(|thread| {
                        thread.id.as_ref() == Some(&current)
                            && (current != thread_id || thread.can_accept_direct_input)
                    })
                    .and_then(|thread| thread.spawned_by)
                    .ok_or_else(changed)?;
            }
            Ok::<_, CodexError>(())
        })
        .await
        .map_err(|_| changed())??;
        call.check()?;
        drop(payer);
        call_codex_session(inbound, |reply| CodexSessionCall::ReopenThread {
            thread_id: thread_id.clone(),
            source: CodexHelperReopen::Approval {
                root: reading.thread_id.clone(),
                account: reading.provider_account_id.clone(),
                connection: Arc::clone(&connection),
            },
            reply,
        })
        .await??;
    }
    let _payer = call.hold()?;
    if !service.registered_on(inbound, &reading.thread_id)
        || !service.registered_on(inbound, &thread_id)
    {
        return Err(changed());
    }
    connection
        .request(
            THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD,
            &ThreadApproveGuardianDeniedActionParams { event, thread_id },
        )
        .await?;
    Ok(())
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
            "turnId": "turn-3",
            "action": {"type": "command", "command": "rm -rf build"},
        });
        let allow = controls.override_denial(OverrideDenialParams {
            session_id: session.task.record.session_id,
            run_id: new_run_id(),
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
            let approved = script.next_sent().await;
            assert_eq!(approved["method"], "thread/approveGuardianDeniedAction");
            assert_eq!(approved["params"]["threadId"], "thread-left");
            assert_eq!(
                approved["params"]["event"], denial,
                "the stored block goes as sent"
            );
            script.answer(&approved, &json!({}));
        };
        let (allowed, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(task.drive(allow), flow) }),
        )
        .await
        .expect("the approval settles");
        allowed.expect("Codex takes the approval");

        let idle_denial = json!({"threadId": TEST_THREAD, "turnId": "turn-4"});
        let allow_idle = controls.override_denial(OverrideDenialParams {
            session_id: session.task.record.session_id,
            run_id: new_run_id(),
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
        allowed_idle.expect("Codex records the approval on the idle conversation");
    }
}
