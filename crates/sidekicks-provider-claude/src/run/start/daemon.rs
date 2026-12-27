//! Opening the daemon's own turns after any process relaunch.
use std::error::Error;

use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{DaemonTurnBindingError, DaemonTurnProcess};
use sidekicks_provider::port::session_message_reading_publisher::WebhookHandoff;

use super::{
    ClaudeDaemonTurnOpening, ClaudeRunStart, ClaudeTurnAuthority, OpeningSource,
    claude_session_unavailable,
};
use crate::run::routes::{ClaudeBoundRun, ClaudeTurnOpener};
use crate::session::errors::ClaudeSessionUnavailableReason;
use crate::session::permissions::hold_claude_permission_sends;

impl ClaudeDaemonTurnOpening {
    /// Keep admission and binding on the same process requirement, including after waits.
    pub(super) fn process(&self) -> DaemonTurnProcess {
        match self {
            Self::Provider => DaemonTurnProcess::ProviderStarted,
            Self::Narration { .. } => DaemonTurnProcess::LiveOnly,
            Self::Text { .. } | Self::Command { .. } | Self::Peer { .. } => {
                DaemonTurnProcess::OpenWhenAbsent
            }
        }
    }
}

impl ClaudeRunStart {
    // Only turns the daemon initiates can open a process. A narration also requires
    // the existing process. A turn Claude Code started runs inline on the provider task.
    pub(super) async fn start_turn(
        &self,
        session_id: SessionId,
        run_id: RunId,
        provider: ProviderId,
        opening: Option<ClaudeDaemonTurnOpening>,
        started: Option<ExecutionPosture>,
    ) -> Result<ExecutionPosture, Box<dyn Error + Send + Sync>> {
        let opening = opening.ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::RunAlreadyDispatched,
                session_id,
                Some(run_id),
            )
        })?;
        let process = opening.process();
        let binding = self
            .bindings
            .open_daemon_turn_binding(run_id, session_id, provider, process)
            .await?;
        let run = ClaudeBoundRun {
            run_id,
            binding_id: binding.binding_id,
        };
        let mut source = OpeningSource::Daemon(&binding.delivery, None);
        let (text, message_id, attachment_blocks) = match opening {
            opening
            @ (ClaudeDaemonTurnOpening::Provider | ClaudeDaemonTurnOpening::Peer { .. }) => {
                self.routes
                    .hold_turn(
                        run_id,
                        session_id,
                        run.binding_id.clone(),
                        ClaudeTurnOpener::ClaudeCode,
                    )
                    .map_err(|_held| {
                        DriverError::from(claude_session_unavailable(
                            ClaudeSessionUnavailableReason::SessionTurnInFlight,
                            session_id,
                            Some(run_id),
                        ))
                    })?;
                let _permissions = hold_claude_permission_sends(session_id).await;
                let live = self
                    .live_session(session_id)
                    .inspect_err(|_| self.routes.unbind_run(run_id))?;
                if let Some(stream) = self.streams.get(session_id) {
                    stream
                        .prepare_speed_send(&live)
                        .await
                        .inspect_err(|_| self.routes.unbind_run(run_id))?;
                }
                let sent = self
                    .confirm_delivery(
                        &live,
                        run_id,
                        Some(&binding.delivery),
                        started.map_or(ClaudeTurnAuthority::Live, ClaudeTurnAuthority::Started),
                    )
                    .await
                    .inspect_err(|_| self.routes.unbind_run(run_id))?;
                live.record_served_binding(run.binding_id);
                if let ClaudeDaemonTurnOpening::Peer {
                    inbox,
                    frame,
                    webhook,
                } = opening
                {
                    if let Some((subscription_id, message_id)) = webhook {
                        let handoff = WebhookHandoff {
                            subscription_id,
                            message_id,
                            session_id,
                            account_id: live.admitted_provider_account_id(),
                            native: live.provider_session_id.clone(),
                        };
                        let allowed = self
                            .restarts
                            .ports
                            .session_message_readings
                            .require_port()
                            .inspect_err(|_| self.routes.unbind_run(run_id))?
                            .verify_webhook(handoff)
                            .await
                            .inspect_err(|_| self.routes.unbind_run(run_id))?;
                        if !allowed {
                            self.routes.unbind_run(run_id);
                            return Err(
                                "The webhook no longer belongs to this conversation.".into()
                            );
                        }
                    }
                    crate::inbox::deliver::write_frame(
                        &crate::inbox::deliver::ClaudeInboxReceiver::Hosted {
                            inbox: &inbox,
                            start: self,
                            live: &live,
                        },
                        &frame,
                    )
                    .await
                    .inspect_err(|_| self.routes.unbind_run(run_id))
                    .map_err(crate::inbox::deliver::ClaudeInboxDeliveryError::into_driver)?;
                }
                return Ok(sent);
            }
            ClaudeDaemonTurnOpening::Text {
                text,
                message_id,
                attachment_blocks,
            } => (text, message_id, attachment_blocks),
            ClaudeDaemonTurnOpening::Command {
                name,
                text,
                message_id,
            } => {
                source = OpeningSource::Daemon(&binding.delivery, Some(name));
                (text, message_id, Vec::new())
            }
            ClaudeDaemonTurnOpening::Narration {
                text,
                message_id,
                target,
            } => {
                source = OpeningSource::Narration(target, &binding.delivery);
                (text, message_id, Vec::new())
            }
        };
        // A relaunch the process's launch-held rules owe goes first where it is due, so the turn
        // starts on the process that replaced it.
        self.restarts.relaunch_owed_before_turn(session_id).await?;
        // Read again: the session may have closed or moved to another process meanwhile, or its
        // process was opened by the binding just now. A narration's process gone before the queue
        // let it go ends the run as the live-only binding would, so the start reads it typed.
        let Some(live) = self
            .slots
            .live_session(session_id)
            .filter(|live| match &source {
                OpeningSource::Narration(target, _) => target.owns(live),
                OpeningSource::Message(..) | OpeningSource::Daemon(..) => true,
            })
        else {
            if process == DaemonTurnProcess::LiveOnly {
                return Err(Box::new(DaemonTurnBindingError::NoProviderSession {
                    session_id,
                }));
            }
            return Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveSession,
                session_id,
                Some(run_id),
            )
            .into());
        };
        self.open_turn(&live, run, &text, message_id, attachment_blocks, source)
            .await
            .map_err(Into::into)
    }
}
