//! Applies the settings a run carries before the first user frame reaches the process.

use std::sync::Arc;

use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_std::mutex_lock::lock;

use super::ClaudeRunStart;
use crate::session::controls::claude_full_model_id;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::set_claude_model;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudeFlagSettings, ClaudeSettingsReply, ClaudeThinkingDisplay,
};
use crate::session::ultracode::{read_claude_ultracode, requested_claude_ultracode};

impl ClaudeRunStart {
    /// Applies changed settings to the session alone and reads back the effective level.
    /// A refused request fails the start with Claude Code's own error.
    pub(crate) async fn apply_turn_settings(
        &self,
        live: &Arc<LiveClaudeSession>,
        params: &StartRunParams,
    ) -> Result<(), DriverError> {
        let (model, effort, ultracode) = {
            let settings = lock(&live.settings);
            let model = params.model.as_ref().filter(|model| {
                model.as_str() != settings.running_model
                    && claude_full_model_id(&live.initialize, model.as_str())
                        != claude_full_model_id(&live.initialize, &settings.running_model)
            });
            let effort = RequestedEffort::change_for_turn(
                params.effort.as_ref(),
                settings.effort.as_ref(),
                params.model.is_some(),
            );
            let ultracode = requested_claude_ultracode(&params.options)
                .filter(|is_on| settings.ultracode_requested != Some(*is_on));
            (model, effort, ultracode)
        };
        if model.is_none() && effort.is_none() && ultracode.is_none() {
            return Ok(());
        }
        let channel = &*live.channel;
        if let Some(model) = model {
            let full_id = claude_full_model_id(&live.initialize, model.as_str());
            set_claude_model(channel, live.agent_id, &full_id).await?;
            self.refuse_unless_live(live, params.run_id)?;
            lock(&live.settings).running_model = full_id;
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
        }
        if effort.is_some() || ultracode.is_some() {
            channel
                .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                    settings: ClaudeFlagSettings {
                        effort_level: effort.as_ref().map(|level| match level {
                            RequestedEffort::Level(level) => Some(level.as_str().to_owned()),
                            RequestedEffort::ModelDefault => None,
                        }),
                        ultracode,
                        ..ClaudeFlagSettings::default()
                    },
                })
                .await?;
            self.refuse_unless_live(live, params.run_id)?;
        }
        let answer = channel
            .send_control_request(ClaudeControlRequest::GetSettings {})
            .await?;
        self.refuse_unless_live(live, params.run_id)?;
        let reply = ClaudeSettingsReply::read(answer.response.as_deref());
        let mut settings = lock(&live.settings);
        if let Some(effort) = effort {
            settings.effort = Some(effort);
        }
        if let Some(is_on) = ultracode {
            settings.ultracode_requested = Some(is_on);
        }
        settings.applied_effort = reply.applied_effort();
        settings.ultracode = read_claude_ultracode(&reply);
        drop(settings);
        self.handshakes.binding_changed(live.session_id);
        Ok(())
    }
}
