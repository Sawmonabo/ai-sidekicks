//! The Claude leg of the output-speed axis: the level a process is told with
//! `apply_flag_settings {fastMode}`, after every spawn and before a run that changes it. A level
//! the driver's table does not list runs at standard, and a refusal leaves the process on the level
//! it held; either way the declared state, not the request, says what the process runs at.

use std::io;
use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::delivery::stream::ClaudeSessionStream;
use crate::run::start::ClaudeRunStart;
use crate::session::errors::ClaudeSessionError;
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeControlRequest, ClaudeFlagSettings};
use crate::session::transport::declarations::ClaudeInitializeDeclaration;
use crate::session::transport::user_message::{
    ClaudeUserFrame, ClaudeWriteAttempt, ClaudeWriteDelivery,
};

/// Resolve carried levels on this process, falling back to standard when the model no longer
/// offers Fast. The current on, off or cooldown state is separate from eligibility.
pub(crate) fn resolve_claude_output_speed(
    initialize: &ClaudeInitializeDeclaration,
    model: &str,
    level: &str,
) -> &'static str {
    DESCRIPTOR
        .fast_output_speed
        .filter(|fast| {
            *fast == level
                && initialize.fast_mode.fast_mode_state.is_some()
                && initialize
                    .offered_model(model)
                    .is_some_and(|row| row.supports_fast_mode)
        })
        .unwrap_or(DESCRIPTOR.standard_output_speed)
}

/// Apply the requested default or the temporary override for this opening.
/// Fails on an unsupported one-turn choice or a failed control exchange.
pub(crate) async fn apply_turn_speed(
    live: &LiveClaudeSession,
    params: Option<&StartRunParams>,
    stream: Option<&ClaudeSessionStream>,
    run_id: RunId,
) -> Result<(), DriverError> {
    if let Some(stream) = stream {
        stream.prepare_speed_send(live).await?;
    }
    let (persistent, model) = {
        let settings = lock(&live.settings);
        (
            settings.applied_output_speed.clone(),
            settings.running_model.clone(),
        )
    };
    let single = params.and_then(|params| params.output_speed_for_turn.as_ref());
    let requested = single
        .or_else(|| params.and_then(|params| params.output_speed.as_ref()))
        .map(FreeFormText::as_str)
        .or(persistent.as_deref())
        .map(|level| resolve_claude_output_speed(&live.initialize, &model, level));
    if let Some(level) = single
        && (live.initialize.fast_mode.fast_mode_state.is_none()
            || requested != Some(level.as_str()))
    {
        return Err(ProviderAxisInvalid::output_speed(live.agent_id, level.as_str()).into());
    }
    if persistent.as_deref() == requested {
        return Ok(());
    }
    let temporary = if single.is_some() {
        let stream = stream.ok_or_else(|| {
            crate::run::start::claude_session_unavailable(
                crate::session::errors::ClaudeSessionUnavailableReason::NoLiveSession,
                live.session_id,
                Some(run_id),
            )
        })?;
        stream.check_speed_owner(live)?;
        Some(stream)
    } else {
        None
    };
    match apply_claude_output_speed(&*live.channel, live.session_id, requested).await {
        Ok(()) => {}
        Err(ClaudeSessionError::ControlRequestRefused { .. }) => return Ok(()),
        Err(error) => {
            if temporary.is_some() {
                report_speed_cleanup(live.session_id, restore_output_speed(live).await);
            }
            return Err(error.into());
        }
    }
    if let Some(stream) = temporary {
        stream.hold_turn_speed(run_id);
    } else {
        lock(&live.settings).applied_output_speed = requested.map(str::to_owned);
    }
    Ok(())
}

/// Restore the exact prior override, including the absence of one.
pub(crate) async fn restore_output_speed(
    live: &LiveClaudeSession,
) -> Result<(), ClaudeSessionError> {
    let prior = lock(&live.settings).applied_output_speed.clone();
    if let Err(error) =
        apply_claude_output_speed(&*live.channel, live.session_id, prior.as_deref()).await
    {
        live.channel.terminate().await;
        return Err(error);
    }
    Ok(())
}

/// Cleanup cannot replace the original failure or undo a completed turn. Keep the
/// reason for a failed restore without publishing the provider's reply.
pub(crate) fn report_speed_cleanup(session_id: SessionId, result: Result<(), ClaudeSessionError>) {
    let Err(error) = result else { return };
    let reason = match error {
        ClaudeSessionError::Unavailable { .. } => "session unavailable",
        ClaudeSessionError::InputUnwritable(_) => "input unavailable",
        ClaudeSessionError::Unanswered { .. } => "request unanswered",
        ClaudeSessionError::ControlRequestRefused { .. } => "request refused",
        ClaudeSessionError::SandboxUnavailable { .. } => "sandbox unavailable",
        ClaudeSessionError::ModelNotOffered { .. } => "model unavailable",
        ClaudeSessionError::SessionAlreadyLive { .. } => "session already live",
    };
    tracing::warn!(%session_id, reason, "Claude could not restore the prior output speed");
}

impl ClaudeRunStart {
    /// A continuation, steer or command may reach an idle process before the arrivals
    /// task handles its last result. Keep an active turn's speed through a midturn steer.
    pub(crate) async fn write_follow_up(
        &self,
        live: &Arc<LiveClaudeSession>,
        mut frame: ClaudeUserFrame,
    ) -> ClaudeWriteAttempt {
        let _hold = hold_claude_permission_sends(live.session_id).await;
        let stream = self.streams.get(live.session_id);
        let prepared = async {
            if let Some(stream) = &stream {
                stream
                    .prepare_speed_send(live)
                    .await
                    .map_err(io::Error::other)?;
            }
            self.restarts
                .check_live_writer(live)
                .await
                .map_err(io::Error::other)
        }
        .await;
        if let Err(cause) = prepared {
            if let Some(hand) = frame.continuation {
                hand.finish(Err(ClaudeWriteDelivery::Unsent));
            }
            return ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Unsent,
                cause,
            };
        }
        live.guard_writer(&mut frame);
        if let Some(stream) = stream {
            stream.guard_turn_speed(&mut frame);
        }
        live.channel.write_user_frame(frame).await
    }
}

/// Send a process override or clear the previous one. Fails on refusal or transport failure.
pub(crate) async fn apply_claude_output_speed(
    channel: &dyn ClaudeProcessChannel,
    session_id: SessionId,
    applied: Option<&str>,
) -> Result<(), ClaudeSessionError> {
    let answer = channel
        .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
            settings: ClaudeFlagSettings {
                fast_mode: Some(applied.map(|level| level != DESCRIPTOR.standard_output_speed)),
                ..ClaudeFlagSettings::default()
            },
        })
        .await;
    match answer {
        Ok(_) => Ok(()),
        Err(error @ ClaudeSessionError::ControlRequestRefused { .. }) => {
            emit_driver_diagnostic(&DriverDiagnosticRecord {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: None,
                kind: DriverDiagnosticKind::OutputSpeedApplyRefused,
                raw_wire_type: None,
                disposition_reason: "the provider refused the output-speed level; the process \
                                     keeps the level it held and the run's declared state \
                                     reports it"
                    .to_owned(),
                // The level is the driver's own word; the provider's error text is untrusted and
                // stays out.
                details: [
                    ("sessionId".to_owned(), json!(session_id)),
                    ("refusedLevel".to_owned(), json!(applied)),
                ]
                .into_iter()
                .collect(),
            });
            Err(error)
        }
        Err(failure) => Err(failure),
    }
}
