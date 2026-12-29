//! Opening the daemon's own turns after any process relaunch.
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::error::{DriverError, is_session_process_unavailable};
use sidekicks_provider::driver::ports::PreparedMessage;
use sidekicks_provider::driver::run_control::{DaemonTurnBindingError, DaemonTurnProcess};
use sidekicks_provider::driver::session_messages::{EventGrant, RequestNotSent};
use sidekicks_provider::port::session_message_reading_publisher::EventHandoff;

use super::{
    ClaudeDaemonTurnOpening, ClaudeRunStart, ClaudeTurnAuthority, OpeningSource,
    claude_session_unavailable,
};
use crate::inbox::deliver::ClaudeInboxDeliveryError;
use crate::run::routes::{ClaudeBoundRun, ClaudeTurnOpener};
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::ClaudeUserFrame;

// Only process and frame changes during preparation can return the update.
// The inbox itself has separate evidence once the first byte can leave.
fn receiver_changed(error: &(dyn Error + 'static)) -> bool {
    is_session_process_unavailable(error)
        || std::iter::successors(Some(error), |&cause| cause.source()).any(|cause| {
            matches!(
                cause.downcast_ref::<ClaudeSessionError>(),
                Some(
                    ClaudeSessionError::Unavailable {
                        reason: ClaudeSessionUnavailableReason::NoLiveSession
                            | ClaudeSessionUnavailableReason::ProcessExited
                            | ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
                        ..
                    } | ClaudeSessionError::InputUnwritable(_)
                )
            )
        })
}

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
    /// Reserve a physical message id before the process can see this write.
    pub(crate) async fn prepare_message(
        &self,
        session_id: SessionId,
        item_id: QueueItemId,
    ) -> Result<PreparedMessage, DriverError> {
        self.restarts
            .ports
            .message_taken
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .prepare_message(session_id, item_id)
            .await
    }

    /// Only a scoped queue hand needs an additional check before its first byte.
    pub(crate) fn guard_bridge(
        &self,
        live: &Arc<LiveClaudeSession>,
        frame: &mut ClaudeUserFrame,
        grants: &[BridgeGrant],
    ) {
        if grants.is_empty() {
            return;
        }
        let recipient = live.bridge_recipient();
        let grants = grants.to_vec();
        let start = self.clone();
        let process = Arc::downgrade(live);
        frame.require_current(move |accepted| {
            if accepted == 0
                && (!process.upgrade().is_some_and(|live| start.is_live(&live))
                    || !grants.iter().all(&recipient))
            {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        });
    }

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
        let delivery;
        let mut source = OpeningSource::Daemon(&binding.delivery, None);
        let (text, message_id, attachment_blocks) = match opening {
            opening
            @ (ClaudeDaemonTurnOpening::Provider | ClaudeDaemonTurnOpening::Peer { .. }) => {
                let watch = if let ClaudeDaemonTurnOpening::Peer {
                    event: Some((EventGrant::RequestWatch(_), id)),
                    ..
                } = &opening
                {
                    Some(*id)
                } else {
                    None
                };
                let posture = || {
                    if self.engine.has_reached_token_limit(run_id)
                        || self.engine.has_reached_turn_cap(run_id)
                        || self
                            .streams
                            .get(session_id)
                            .is_some_and(|stream| stream.is_turn_ending_for_interrupt(run_id))
                    {
                        return None;
                    }
                    binding.delivery.current(run_id)
                };
                let before_frame = |cause: Box<dyn Error + Send + Sync>| {
                    if let Some(message_id) = watch
                        && receiver_changed(cause.as_ref())
                    {
                        return Box::new(RequestNotSent {
                            message_id,
                            retry: posture().is_some(),
                            cause,
                        }) as Box<dyn Error + Send + Sync>;
                    }
                    cause
                };
                // The binding may have opened the receiving process. Settle it before
                // holding either the turn or permission sends. Never block the reader.
                let receiver = if matches!(&opening, ClaudeDaemonTurnOpening::Peer { .. }) {
                    let live = self
                        .live_session(session_id)
                        .map_err(|error| before_frame(error.into()))?;
                    live.wait_for_relaunch().await;
                    Some(live)
                } else {
                    None
                };
                self.routes
                    .hold_turn(
                        run_id,
                        session_id,
                        run.binding_id,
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
                let live = if let Some(receiver) = receiver {
                    self.refuse_unless_live(&receiver, run_id)
                        .map_err(|error| before_frame(error.into()))?;
                    receiver
                } else {
                    self.live_session(session_id)
                        .inspect_err(|_| self.routes.unbind_run(run_id))?
                };
                if let Some(stream) = self.streams.get(session_id) {
                    stream
                        .prepare_speed_send(&live)
                        .await
                        .map_err(|error| before_frame(error.into()))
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
                    .map_err(|error| before_frame(error.into()))
                    .inspect_err(|_| self.routes.unbind_run(run_id))?;
                if let ClaudeDaemonTurnOpening::Peer {
                    inbox,
                    frame,
                    event,
                } = opening
                {
                    if let Some((grant, message_id)) = event {
                        let handoff = EventHandoff {
                            grant,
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
                            .verify_event(handoff)
                            .await
                            .inspect_err(|_| self.routes.unbind_run(run_id))?;
                        if !allowed {
                            self.routes.unbind_run(run_id);
                            return Err("The event no longer belongs to this conversation.".into());
                        }
                    }
                    // Both the host read and the socket can outlast the original turn.
                    let active = || {
                        if self.routes.lead_run_on(session_id)?.run_id != run_id {
                            return None;
                        }
                        posture()
                    };
                    let allowed = || active().as_ref() == Some(&sent);
                    crate::inbox::deliver::write_frame(
                        &crate::inbox::deliver::ClaudeInboxReceiver::Hosted {
                            inbox: &inbox,
                            start: self,
                            live: &live,
                            watch: watch.map(|_| &allowed as &(dyn Fn() -> bool + Sync)),
                        },
                        &frame,
                    )
                    .await
                    .map_err(|error| {
                        if let Some(message_id) = watch
                            && matches!(error, ClaudeInboxDeliveryError::Refused(_))
                        {
                            return DriverError::Internal(Box::new(RequestNotSent {
                                message_id,
                                retry: active().is_some(),
                                cause: Box::new(error),
                            }));
                        }
                        error.into_driver()
                    })
                    .inspect_err(|_| self.routes.unbind_run(run_id))?;
                }
                return Ok(sent);
            }
            ClaudeDaemonTurnOpening::Text {
                text,
                message_id,
                attachment_blocks,
                grant,
            } => {
                if let Some(grant) = grant {
                    delivery = binding.delivery.clone().with_grants([grant]);
                    source = OpeningSource::Daemon(&delivery, None);
                }
                (text, message_id, attachment_blocks)
            }
            ClaudeDaemonTurnOpening::Command {
                check,
                text,
                message_id,
            } => {
                source = OpeningSource::Daemon(&binding.delivery, Some(check));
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
