//! The checks a started process passes before it is adopted: the model it runs is one its build
//! offers, or one Claude Code takes at the switch; the effort asked for is one the offered model
//! lists; it can run at the session's level; and the output speed and the Ultracode value asked
//! for are set on it, with the person's compaction bound.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::session_control::permission_level_not_offered;

use super::errors::ClaudeEstablishmentError;
use super::{ClaudeModelCheck, ClaudeSessionEstablishment};
use crate::compaction::bound::{ClaudeCompactionProcess, apply_claude_compaction_bound};
use crate::output_speed::apply_claude_output_speed;
use crate::session::errors::{ClaudeSessionError, record_unheard_claude_failure};
use crate::session::permission_level::{can_run_claude_level, read_claude_sandbox_support};
use crate::session::transport::control::{ClaudeControlRequest, ClaudeControlSubtype};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::session::ultracode::{ClaudeUltracodeReading, apply_claude_ultracode};
use crate::spawn::launch::installed_build::ClaudeStartedSession;

impl ClaudeSessionEstablishment {
    /// Checks `started` before it is adopted and answers the output speed it took and
    /// Ultracode's state once the value asked for is set. A model the build's catalog does not
    /// list is set once with `set_model`, whose refusal answers `ModelNotOffered` for `agent_id`,
    /// the session's lead; an effort a listed model does not list fails `AxisNotOffered` on the
    /// effort axis; fails `LevelNotOffered` where Claude Code cannot run the session's level. The
    /// person's compaction bound is set as Claude Code's own keys, a failure to set it reported as
    /// a diagnostic.
    pub(super) async fn check_started(
        &self,
        started: &ClaudeStartedSession,
        legs: &ClaudeSpawnBoundLegs,
        agent_id: AgentId,
        provider_account_id: &ProviderAccountId,
        output_speed: Option<&str>,
        (model_check, ultracode): (ClaudeModelCheck, Option<bool>),
    ) -> Result<(Option<String>, Option<ClaudeUltracodeReading>), ClaudeEstablishmentError> {
        let session_id = legs.session_id;
        let channel = &*started.channel;
        let offered = started.initialize.offered_model(&legs.model);
        if let (
            ClaudeModelCheck::Checked {
                effort: Some(effort),
            },
            Some(offered),
        ) = (&model_check, offered)
        {
            ProviderAxisInvalid::check_effort(agent_id, effort, offered.effort_levels.as_deref())
                .map_err(ClaudeEstablishmentError::AxisNotOffered)?;
        }
        if matches!(model_check, ClaudeModelCheck::Checked { .. }) && offered.is_none() {
            // An unlisted model may still run; Claude Code's own check of it decides.
            channel
                .send_control_request(ClaudeControlRequest::SetModel {
                    model: legs.model.clone(),
                })
                .await
                .map_err(|error| match error {
                    ClaudeSessionError::ControlRequestRefused {
                        subtype: ClaudeControlSubtype::SetModel,
                        provider_error,
                    } => ClaudeSessionError::ModelNotOffered {
                        agent_id,
                        model: legs.model.clone(),
                        provider_error,
                    },
                    error @ (ClaudeSessionError::Unavailable { .. }
                    | ClaudeSessionError::InputUnwritable(_)
                    | ClaudeSessionError::AuthenticationRequired { .. }
                    | ClaudeSessionError::Unanswered { .. }
                    | ClaudeSessionError::ControlRequestRefused { .. }
                    | ClaudeSessionError::ModelNotOffered { .. }
                    | ClaudeSessionError::SessionAlreadyLive { .. }) => error,
                })?;
        }
        if let Some(posture) = &legs.execution_posture {
            let can_run_sandbox = read_claude_sandbox_support(
                &self.sources,
                &legs.spawn_environment,
                &legs.working_directory,
                Some(session_id),
            )
            .await;
            let level = posture.permission_level();
            if !can_run_claude_level(
                level,
                &legs.model,
                &started.initialize.auto_mode_models,
                can_run_sandbox,
            ) {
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
        if let Some(percent) = legs.auto_compact_percent
            && let Err(error) = apply_claude_compaction_bound(
                &self.figures,
                &process,
                &legs.model,
                provider_account_id,
                percent,
            )
            .await
        {
            record_unheard_claude_failure(
                DriverDiagnosticKind::CompactionBoundApplyFailed,
                session_id,
                "setting the compaction bound",
                &*error,
            );
        }
        Ok((applied, ultracode))
    }
}
