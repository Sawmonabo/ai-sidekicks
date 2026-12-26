//! Applies the settings a run carries before the first user frame reaches the process.

use std::sync::Arc;

use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_std::mutex_lock::lock;

use super::ClaudeRunStart;
use crate::compaction::bound::reapply_claude_compaction_bound;
use crate::session::controls::claude_full_model_id;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::state::{ClaudeLiveSettings, LiveClaudeSession, PendingSettings};
use crate::session::transport::channel::set_claude_model;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudeSettingsReply, ClaudeThinkingDisplay,
};
use crate::session::ultracode::{read_claude_ultracode, requested_claude_ultracode};
use crate::spawn::legs::assert_claude_session_realization;

// Use the same resolved id when checking the launch prompt and switching the model in place.
fn changed_model(
    live: &LiveClaudeSession,
    settings: &ClaudeLiveSettings,
    params: &StartRunParams,
) -> Option<String> {
    params
        .model
        .as_ref()
        .filter(|model| !settings.runs_model(&live.initialize, model.as_str()))
        .map(|model| claude_full_model_id(&live.initialize, model.as_str()))
}

impl ClaudeRunStart {
    /// Resolve a change to the agent prompt before binding the run or reserving its message.
    pub(crate) async fn prepare_opening_model(
        &self,
        live: Arc<LiveClaudeSession>,
        params: &StartRunParams,
    ) -> Result<Arc<LiveClaudeSession>, DriverError> {
        let legs = &live.spawn_bound_legs;
        if legs.auto_memory == Some(false) || !legs.uses_agent_memory() {
            return Ok(live);
        }
        let model = changed_model(&live, &lock(&live.settings), params);
        let Some(model) = model else {
            return Ok(live);
        };
        if !self.is_live(&live) || live.agent_id != params.opening.agent_id {
            return Err(session_process_unavailable(live.session_id).into());
        }
        let process = self.restarts.select_opening_model(live, model).await?;
        if !self.is_live(&process) {
            return Err(session_process_unavailable(process.session_id).into());
        }
        assert_claude_session_realization(params, &process)?;
        Ok(process)
    }

    /// Applies changed settings to the session alone and reads back the effective level.
    /// A refused request fails the start with Claude Code's own error.
    pub(crate) async fn apply_turn_settings(
        &self,
        live: &Arc<LiveClaudeSession>,
        params: &StartRunParams,
    ) -> Result<(), DriverError> {
        let (model, effort_changed, ultracode) = {
            let settings = lock(&live.settings);
            let model = changed_model(live, &settings, params);
            let effort_changed = RequestedEffort::changes_for_turn(
                params.effort.as_ref(),
                settings.effort.as_ref(),
                params.model.is_some(),
            );
            let ultracode = requested_claude_ultracode(&params.options)
                .filter(|is_on| settings.ultracode_requested != Some(*is_on));
            (model, effort_changed, ultracode)
        };
        let channel = &*live.channel;
        if let Some(full_id) = model {
            let turn = live.compaction_changes.lock().await;
            let permissions = hold_claude_permission_sends(live.session_id).await;
            self.refuse_unless_live(live, params.run_id)?;
            set_claude_model(channel, live.agent_id, &full_id).await?;
            self.refuse_unless_live(live, params.run_id)?;
            self.accept_model(live, full_id, PendingSettings::ThinkingDisplay);
            drop(permissions);
            reapply_claude_compaction_bound(&self.figures, live, turn).await;
            live.inspector_reads.wait_for_memory(live.session_id).await;
            self.refuse_unless_live(live, params.run_id)?;
        }
        let pending = lock(&live.settings).pending_settings.clone();
        if matches!(pending.as_deref(), Some(PendingSettings::ThinkingDisplay)) {
            // Only a lead has this port. Check the model Claude actually accepted
            // before the turn takes the permission-send hold.
            if let Some(follower) = self.restarts.ports.session_level_followers.port() {
                follower
                    .reconcile_reviewed(live.session_id)
                    .await
                    .map_err(DriverError::Internal)?;
                self.refuse_unless_live(live, params.run_id)?;
            }
            channel
                .send_control_request(ClaudeControlRequest::SetMaxThinkingTokens {
                    thinking_display: ClaudeThinkingDisplay::Summarized,
                })
                .await?;
            self.refuse_unless_live(live, params.run_id)?;
            lock(&live.settings).pending_settings = Some(Arc::new(PendingSettings::Read));
        }
        if effort_changed || ultracode.is_some() {
            channel
                .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                    settings: ClaudeFlagSettings {
                        effort_level: effort_changed.then(|| match &params.effort {
                            Some(RequestedEffort::Level(level)) => Some(level.as_str().to_owned()),
                            Some(RequestedEffort::ModelDefault) | None => None,
                        }),
                        ultracode,
                        ..ClaudeFlagSettings::default()
                    },
                })
                .await?;
            self.refuse_unless_live(live, params.run_id)?;
            {
                let mut settings = lock(&live.settings);
                if effort_changed {
                    settings.effort.clone_from(&params.effort);
                }
                if let Some(is_on) = ultracode {
                    settings.ultracode_requested = Some(is_on);
                }
                settings.settings_changed(PendingSettings::Read);
            }
            self.handshakes.binding_changed(live.session_id);
        }
        let pending = lock(&live.settings).pending_settings.clone();
        if let Some(reading) = pending {
            self.read_settings(live, &reading).await?;
            self.refuse_unless_live(live, params.run_id)?;
        }
        Ok(())
    }

    /// Invalidate a model-dependent memory answer synchronously. A provider reroute
    /// arrives on the frame reader, so refresh on a separate task.
    pub(crate) fn accept_model(
        &self,
        live: &Arc<LiveClaudeSession>,
        model: String,
        next: PendingSettings,
    ) -> Arc<PendingSettings> {
        let read = live.inspector_reads.invalidate_memory(live);
        let mut settings = lock(&live.settings);
        let next = match settings.pending_settings.as_deref() {
            Some(PendingSettings::ThinkingDisplay) => PendingSettings::ThinkingDisplay,
            _ => next,
        };
        let reading = settings.accept_model(model, next);
        drop(settings);
        self.handshakes.binding_changed(live.session_id);
        if let Some(read) = read {
            let start = self.clone();
            let live = Arc::clone(live);
            tokio::spawn(async move {
                start.refresh_memory(&live, &read, false).await;
            });
        }
        reading
    }

    /// A failed observation leaves the next turn a read to finish.
    pub(crate) async fn read_rerouted_settings(
        &self,
        live: &Arc<LiveClaudeSession>,
        reading: &Arc<PendingSettings>,
    ) {
        if let Err(error) = self.read_settings(live, reading).await {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                live.session_id,
                "reading Claude Code's settings after a model change",
                &error,
            );
        }
    }

    async fn read_settings(
        &self,
        live: &Arc<LiveClaudeSession>,
        reading: &Arc<PendingSettings>,
    ) -> Result<(), DriverError> {
        if !self.is_live(live) || !lock(&live.settings).awaits_settings(reading) {
            return Ok(());
        }
        let answer = live
            .channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await?;
        if !self.is_live(live) {
            return Ok(());
        }
        let reply = ClaudeSettingsReply::read(answer.response.as_deref());
        let mut settings = lock(&live.settings);
        if !settings.awaits_settings(reading) {
            return Ok(());
        }
        if matches!(reading.as_ref(), PendingSettings::Read) {
            settings.pending_settings = None;
        }
        settings.applied_effort = reply.applied_effort();
        settings.ultracode = read_claude_ultracode(&reply);
        drop(settings);
        self.handshakes.binding_changed(live.session_id);
        Ok(())
    }
}
