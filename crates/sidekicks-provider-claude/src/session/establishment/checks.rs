//! Checks the started model and permission level, then applies speed, Ultracode and compaction
//! before the process starts taking turns.

use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::{ResolvedModel, permission_level_not_offered};
use sidekicks_provider::run::posture::compose_execution_posture;

use super::errors::ClaudeEstablishmentError;
use super::{ClaudeModelCheck, ClaudeSessionEstablishment};
use crate::compaction::bound::{
    ClaudeCompaction, ClaudeCompactionProcess, apply_claude_compaction_bound,
};
use crate::output_speed::{apply_claude_output_speed, resolve_claude_output_speed};
use crate::session::context_reading::{
    read_claude_draft_context, request_claude_context_usage, resolve_claude_model,
};
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::permission_mode::ClaudePermissionModeRecord;
use crate::session::state::ClaudeHeldCommandChoices;
use crate::session::transport::control::ClaudePermissionMode;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::{ClaudeUltracodeReading, apply_claude_ultracode};
use crate::spawn::launch::installed_build::ClaudeStartedSession;

/// The model and settings confirmed for the process being adopted.
pub(super) struct ClaudeStartSettings {
    pub(super) resolved_model: Option<ResolvedModel>,
    pub(super) command_choices: ClaudeHeldCommandChoices,
    pub(super) applied_output_speed: Option<String>,
    pub(super) ultracode_reading: Option<ClaudeUltracodeReading>,
    pub(super) compaction: ClaudeCompaction,
}

impl ClaudeSessionEstablishment {
    /// Verifies the model and applies Reviewed only when this process accepts it.
    /// Fails on an unreadable provider selection or a protection or control failure.
    pub(super) async fn check_started(
        &self,
        started: &ClaudeStartedSession,
        legs: &mut ClaudeSpawnBoundLegs,
        permission_mode: &ClaudePermissionModeRecord,
        output_speed: Option<&str>,
        (model_check, ultracode): (ClaudeModelCheck, Option<bool>),
    ) -> Result<ClaudeStartSettings, ClaudeEstablishmentError> {
        let session_id = legs.session_id;
        let channel = &*started.channel;
        let mut opening_usage = None;
        let (resolved_model, command_choices) = match model_check {
            ClaudeModelCheck::Provider => {
                // system/init follows the first input. The same process can report its model
                // before Reviewed, compaction and the first turn need it.
                opening_usage = request_claude_context_usage(channel).await?;
                let context = read_claude_draft_context(opening_usage.as_deref(), None);
                let model =
                    resolve_claude_model(&started.initialize, context.as_ref(), None, None)?;
                legs.model = model.model_id.as_str().to_owned();
                let opening = context
                    .as_ref()
                    .map(|value| (&started.spawned_version.cli_version, value));
                let choices = self.figures.read_creation_figures(legs, opening);
                (Some(model), choices)
            }
            ClaudeModelCheck::Requested(choices) | ClaudeModelCheck::Inherited(choices) => {
                (None, choices)
            }
        };
        if let Some(posture) = &legs.execution_posture {
            let level = posture.permission_level();
            let expected = permission_mode.running();
            if let Some(actual) = started.initialize.current_permission_mode
                && actual != expected
            {
                let mut send = permission_mode.begin_send(expected);
                if !send
                    .request(channel, actual == ClaudePermissionMode::Auto)
                    .await?
                {
                    return Err(ClaudeEstablishmentError::LevelNotOffered(
                        permission_level_not_offered(level),
                    ));
                }
                send.acknowledge();
            }
            if level == PermissionLevel::Sandboxed
                && started.initialize.sandbox_enabled != Some(true)
            {
                // A continuing turn holds the sandbox at launch. A fresh process receives it
                // after initialize, so the account's sandbox-enabled catalog checks availability.
                let mut levels = self
                    .figures
                    .read_offered_levels(
                        &legs.spawn_environment,
                        legs.guest.clone(),
                        legs.payer.id.clone(),
                    )
                    .await;
                if legs.continues_interrupted_turn {
                    levels.sandbox_enabled = false;
                }
                levels
                    .check_sandbox()
                    .map_err(ClaudeEstablishmentError::LevelNotOffered)?;
            }
            if level == PermissionLevel::Reviewed {
                let available = started.initialize.auto_mode_models.contains(&legs.model)
                    && permission_mode.current_login(&legs.payer.id).await;
                let runs_reviewed = if permission_mode.running() == ClaudePermissionMode::Plan {
                    available
                } else if available {
                    let mut send = permission_mode.begin_send(ClaudePermissionMode::Auto);
                    match send.request(channel, false).await {
                        Ok(true) => {
                            send.acknowledge();
                            true
                        }
                        Err(error) if error.unsupported_control().is_some() => {
                            return Err(error.into());
                        }
                        Ok(false) | Err(ClaudeSessionError::ControlRequestRefused { .. }) => false,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    false
                };
                if !runs_reviewed {
                    if permission_mode.running() != ClaudePermissionMode::Plan {
                        let ask = ClaudePermissionMode::AcceptEdits;
                        let mut send = permission_mode.begin_send(ask);
                        if !send.request(channel, available).await? {
                            return Err(ClaudeEstablishmentError::LevelNotOffered(
                                permission_level_not_offered(PermissionLevel::Ask),
                            ));
                        }
                        send.acknowledge();
                    }
                    legs.execution_posture =
                        Some(compose_execution_posture(PermissionLevel::Ask, None));
                    permission_mode.owe_ask();
                }
            }
        }
        // A fresh process holds no flag setting until it is told again.
        let applied = match output_speed
            .map(|level| resolve_claude_output_speed(&started.initialize, &legs.model, level))
        {
            Some(level) => {
                match apply_claude_output_speed(channel, session_id, Some(level)).await {
                    Ok(()) => Some(level.to_owned()),
                    Err(ClaudeSessionError::ControlRequestRefused { .. }) => None,
                    Err(error) => return Err(error.into()),
                }
            }
            None => None,
        };
        let ultracode = match ultracode {
            Some(is_on) => apply_claude_ultracode(channel, is_on).await?,
            None => None,
        };
        // A bound that cannot be set leaves the process at Claude Code's own point, as it would run
        // with no app; the failure is reported, never the start's.
        let process = ClaudeCompactionProcess {
            channel,
            document_environment: &started.document_environment,
            legs,
            opening_usage: opening_usage.as_deref(),
        };
        let mut compaction = ClaudeCompaction::default();
        if let Some(setting) = legs.auto_compact_percent {
            match apply_claude_compaction_bound(
                &self.figures,
                &process,
                &legs.model,
                &legs.payer.id,
                setting,
                ClaudeCompaction::default(),
            )
            .await
            {
                Ok(applied) => compaction = applied,
                Err(error) => record_unheard_claude_failure(
                    DriverDiagnosticKind::CompactionBoundApplyFailed,
                    session_id,
                    "setting the compaction bound",
                    &*error,
                ),
            }
        }
        Ok(ClaudeStartSettings {
            resolved_model,
            command_choices,
            applied_output_speed: applied,
            ultracode_reading: ultracode,
            compaction,
        })
    }
}
