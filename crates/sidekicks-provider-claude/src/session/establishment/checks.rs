//! Checks the started model and permission level, then applies speed, Ultracode and compaction
//! before the process starts taking turns.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::session_control::permission_level_not_offered;

use super::errors::ClaudeEstablishmentError;
use super::{ClaudeModelCheck, ClaudeSessionEstablishment};
use crate::compaction::bound::{
    ClaudeCompaction, ClaudeCompactionProcess, apply_claude_compaction_bound,
};
use crate::output_speed::apply_claude_output_speed;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::transport::channel::set_claude_model;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::{ClaudeUltracodeReading, apply_claude_ultracode};
use crate::spawn::launch::installed_build::ClaudeStartedSession;

impl ClaudeSessionEstablishment {
    /// Returns the speed, Ultracode reading and compaction setting. Claude Code decides an unlisted model
    /// through `set_model`, and a level the process cannot run fails with `LevelNotOffered`.
    pub(super) async fn check_started(
        &self,
        started: &ClaudeStartedSession,
        legs: &ClaudeSpawnBoundLegs,
        agent_id: AgentId,
        provider_account_id: &ProviderAccountId,
        output_speed: Option<&str>,
        (model_check, ultracode): (ClaudeModelCheck, Option<bool>),
    ) -> Result<
        (
            Option<String>,
            Option<ClaudeUltracodeReading>,
            ClaudeCompaction,
        ),
        ClaudeEstablishmentError,
    > {
        let session_id = legs.session_id;
        let channel = &*started.channel;
        if matches!(model_check, ClaudeModelCheck::Checked)
            && started.initialize.offered_model(&legs.model).is_none()
        {
            set_claude_model(channel, agent_id, &legs.model).await?;
        }
        if let Some(posture) = &legs.execution_posture {
            let level = posture.permission_level();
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
                        provider_account_id.clone(),
                    )
                    .await;
                if legs.continues_interrupted_turn {
                    levels.sandbox_enabled = false;
                }
                levels
                    .check_sandbox()
                    .map_err(ClaudeEstablishmentError::LevelNotOffered)?;
            }
            if level == PermissionLevel::Reviewed
                && !started.initialize.auto_mode_models.contains(&legs.model)
            {
                return Err(ClaudeEstablishmentError::LevelNotOffered(
                    permission_level_not_offered(level),
                ));
            }
        }
        // A fresh process holds no flag setting until it is told again.
        let applied = match output_speed {
            Some(level) => apply_claude_output_speed(channel, session_id, level)
                .await?
                .map(str::to_owned),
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
        };
        let mut compaction = ClaudeCompaction::default();
        if let Some(setting) = legs.auto_compact_percent {
            match apply_claude_compaction_bound(
                &self.figures,
                &process,
                &legs.model,
                provider_account_id,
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
        Ok((applied, ultracode, compaction))
    }
}
