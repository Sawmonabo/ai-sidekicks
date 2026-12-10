//! A steer's write: in the order handed over, after the choice its run is held on is settled, into
//! the run's running turn or, when settling the choice ended the run, as the session's next turn,
//! or into a turn Claude Code started by itself that the next turn meets; none is written into a
//! run whose failure waits for the cut of its turn too long for the window, so the steer waits for
//! the next turn, never behind the cut. A person's `Send now` is written with Claude Code's `now`
//! mark, and held while Claude Code holds an ask open, since `now` would cancel the open card; a
//! helper's steer waits for its hooks.

use std::sync::Arc;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::attachments::{compose_message_text, resolve_message_attachments};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionResponse, SteerPayload, SteerTurnEndedError,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use super::held_steers::ClaudeSteer;
use super::{ClaudeInterventions, ClaudeSteerWriter, applied, no_live_run};
use crate::attachments::compose_claude_attachment_blocks;
use crate::run::controls::{ClaudeChoiceSettling, settle_claude_choice};
use crate::run::routes::{ClaudeChildRunRoute, ClaudeRunRoute};
use crate::run::start::ClaudeDaemonTurnOpening;
use crate::session::errors::ClaudeSessionError;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::{
    ClaudeMessagePriority, ClaudeWriteAttempt, ClaudeWriteDelivery, compose_claude_user_frame,
    is_reset_request, reset_refusal,
};

// Where a steer sent as the session's next turn goes: the run its own turn started, or the run of
// a turn Claude Code started by itself, which takes it instead.
enum ClaudeNextTurn {
    Started(RunId),
    ClaudeCodeTurn(RunId),
}

impl ClaudeInterventions {
    // A steer's place is taken before anything is awaited: the session's fair lock is asked for
    // first and its files read beside it, so steers keep the order they were handed over in. A
    // person's words that would reset the session are refused before anything is held or written.
    pub(super) async fn steer(
        &self,
        run_id: RunId,
        message_id: QueueItemId,
        payload: SteerPayload,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let start = &self.writer.start;
        let session_id = match start.routes.route_of(run_id) {
            Some(ClaudeRunRoute::Lead { session_id, .. }) => session_id,
            Some(ClaudeRunRoute::Child(route)) => return self.steer_helper(route, payload).await,
            Some(ClaudeRunRoute::Apart) | None => return Err(no_live_run(run_id).into()),
        };
        if is_reset_request(payload.content.as_str()) {
            return Err(reset_refusal().into());
        }
        let live = start
            .slots
            .live_session(session_id)
            .ok_or_else(|| no_live_run(run_id))?;
        let order = self.steer_order_for(session_id);
        let (place, attachment_blocks) = futures::join!(
            Arc::clone(&order).lock_owned(),
            compose_claude_attachment_blocks(
                &*start.attachments,
                &session_id,
                &payload.attachments
            )
        );
        let steer = ClaudeSteer {
            run_id,
            message_id,
            content: payload.content.as_str().to_owned(),
            attachment_blocks: attachment_blocks
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
            is_priority: payload.is_priority,
        };
        let asks_closed = if steer.is_priority {
            self.requests.wait_asks_closed(session_id)
        } else {
            None
        };
        let steer = {
            let mut held = lock(&self.writer.held);
            if asks_closed.is_some() || held.is_holding(session_id) {
                if let (Some(hold), Some(closed)) = (held.hold(session_id, steer), asks_closed) {
                    self.writer.release_held_on_close(live, hold, closed, order);
                }
                return Ok(applied());
            }
            steer
        };
        let written = self.writer.write_steer(&live, steer).await;
        drop(place);
        written
    }

    // A helper's steer waits for the helper's next tool call or its finish, where the daemon's
    // hooks hand it over; its files reach it as lines naming their paths.
    async fn steer_helper(
        &self,
        route: ClaudeChildRunRoute,
        payload: SteerPayload,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let order = self.steer_order_for(route.session_id);
        let (place, attachments) = futures::join!(
            order.lock_owned(),
            resolve_message_attachments(
                &*self.writer.start.attachments,
                &route.session_id,
                &payload.attachments
            )
        );
        let words = compose_message_text(
            payload.content.as_str(),
            &attachments.map_err(|error| DriverError::Internal(Box::new(error)))?,
        );
        lock(&self.helper_steers).push(route.session_id, route.agent_id.as_str(), words);
        drop(place);
        Ok(applied())
    }

    fn steer_order_for(&self, session_id: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.steer_order).entry(session_id).or_default())
    }
}

impl ClaudeSteerWriter {
    // Writes the rows a `Send now` held once the open asks close, in order, the first with its
    // `now` mark, after any steer already writing; dropped unwritten when the process ends first.
    fn release_held_on_close(
        &self,
        live: Arc<LiveClaudeSession>,
        hold: u64,
        closed: oneshot::Receiver<()>,
        order: Arc<tokio::sync::Mutex<()>>,
    ) {
        let writer = self.clone();
        tokio::spawn(async move {
            let is_closed = closed.await.is_ok();
            let place = order.lock_owned().await;
            let rows = lock(&writer.held).take_released(live.session_id, hold);
            if is_closed {
                writer.write_released(&live, rows, true).await;
            }
            drop(place);
        });
    }

    // Writes rows no caller waits on, in order, only the first keeping its `now` mark where
    // `keeps_priority`, since a later `now` would cut short the turn the first one starts; a row
    // whose run's turn ended meanwhile starts the session's next turn, and a failure is recorded.
    pub(super) async fn write_released(
        &self,
        live: &Arc<LiveClaudeSession>,
        rows: Vec<ClaudeSteer>,
        keeps_priority: bool,
    ) {
        for (index, mut row) in rows.into_iter().enumerate() {
            row.is_priority &= keeps_priority && index == 0;
            let message_id = row.message_id;
            let written = match self.write_steer(live, row.clone()).await {
                // No caller can take the row back for the run's next turn, so it opens one.
                Err(DriverError::SteerTurnEnded(_)) => {
                    self.send_as_next_turn(live, row).await.map(drop)
                }
                written => written.map(drop),
            };
            if let Err(error) = written {
                tracing::warn!(
                    session_id = %live.session_id,
                    %message_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a held Claude Code steer could not be written"
                );
            }
        }
    }

    // Writes one steer into its run's turn, or sends it as the session's next turn when settling
    // the choice the run was held on ended the run.
    pub(super) async fn write_steer(
        &self,
        live: &Arc<LiveClaudeSession>,
        steer: ClaudeSteer,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let start = &self.start;
        let session_id = live.session_id;
        let stream = start.streams.get(session_id);
        if settle_claude_choice(
            &self.dialogs,
            live,
            steer.run_id,
            ClaudeChoiceSettling::QueuedMessage,
        )
        .await?
        {
            let delivered_run_id = self.send_as_next_turn(live, steer).await?;
            return Ok(ApplyInterventionResponse {
                delivered_run_id: Some(delivered_run_id),
                ..applied()
            });
        }
        // The run's turn may have ended while the steer waited for its place and its files; an
        // idle process would start a turn of its own with it, and a run whose turn did not fit the
        // window is being cut out of the conversation.
        let is_routed = start
            .routes
            .lead_run_on(session_id)
            .is_some_and(|lead| lead.run_id == steer.run_id)
            && start.is_live(live)
            && !stream
                .as_ref()
                .is_some_and(|stream| stream.is_end_held_for_cut(steer.run_id));
        if !is_routed {
            return Err(SteerTurnEndedError {
                run_id: steer.run_id,
            }
            .into());
        }
        let message_uuid = steer.message_id.to_string();
        if let (true, Some(stream)) = (steer.is_priority, &stream) {
            stream.mark_now_steer(&message_uuid);
        }
        // Recorded before the write, since Claude Code may report it taken first.
        lock(&start.prompts).record_written(session_id, steer.run_id, &message_uuid, true);
        let mut frame = compose_claude_user_frame(
            &OutboundText {
                text: steer.content,
                origin: OutboundTextOrigin::HumanText,
            },
            message_uuid.clone(),
            steer.attachment_blocks,
        );
        if steer.is_priority {
            frame.priority = Some(ClaudeMessagePriority::Now);
        }
        match live.channel.write_user_frame(frame).await {
            ClaudeWriteAttempt::Written => Ok(applied()),
            ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Unsent,
                cause,
            } => {
                let carried_run = lock(&start.prompts).record_dropped(session_id, &message_uuid);
                if let Some(stream) = &stream {
                    stream.unmark_now_steer(&message_uuid);
                    // A turn end read while the write ran may have carried the run over for it.
                    if let Some(run_id) = carried_run {
                        stream.release_carried_turn(run_id);
                    }
                }
                Err(ClaudeSessionError::InputUnwritable(cause).into())
            }
            ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Indeterminate,
                cause,
            } => Err(DriverError::Internal(Box::new(cause))),
        }
    }

    // Sends a steer as the session's next turn, its own run, and answers the run it went to; a
    // start refused while the ended run's turn is still held, its end not yet written, tries once
    // more after the turn changes. A start that meets a turn Claude Code started by itself, other
    // than the ended run's, steers it into that turn's run instead, as Claude Code alone takes a
    // message written during its turn; a `Send now` keeps its `now` mark there, as asked.
    async fn send_as_next_turn(
        &self,
        live: &Arc<LiveClaudeSession>,
        steer: ClaudeSteer,
    ) -> Result<RunId, DriverError> {
        let start = &self.start;
        let session_id = live.session_id;
        let sending = &steer;
        let sent = start
            .retry_after_turn_change(session_id, move || async move {
                let started = start
                    .start_daemon_turn(
                        session_id,
                        ClaudeDaemonTurnOpening::Text {
                            text: OutboundText {
                                text: sending.content.clone(),
                                origin: OutboundTextOrigin::HumanText,
                            },
                            message_id: sending.message_id.to_string(),
                            attachment_blocks: sending.attachment_blocks.clone(),
                        },
                    )
                    .await;
                let refusal = match started {
                    Ok(run_id) => return Ok(ClaudeNextTurn::Started(run_id)),
                    Err(refusal) => refusal,
                };
                let claude_code_run = start.find_claude_code_turn_run(session_id, &refusal).await;
                claude_code_run
                    .filter(|run| run.run_id != sending.run_id)
                    .map(|run| ClaudeNextTurn::ClaudeCodeTurn(run.run_id))
                    .ok_or(refusal)
            })
            .await?;
        let run_id = match sent {
            ClaudeNextTurn::Started(run_id) => return Ok(run_id),
            ClaudeNextTurn::ClaudeCodeTurn(run_id) => run_id,
        };
        let joined = ClaudeSteer { run_id, ..steer };
        // Settling a choice that run is held on may end it in turn, which sends the steer on.
        let written = Box::pin(self.write_steer(live, joined)).await?;
        Ok(written.delivered_run_id.unwrap_or(run_id))
    }
}
