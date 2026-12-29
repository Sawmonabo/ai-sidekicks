//! A steer's write: in the order handed over, after the choice its run is held on is settled, into
//! the run's running turn or, when settling the choice ended the run, for the session's next turn,
//! which Claude Code starts with it; a held row whose run's turn ended opens the next turn, or goes
//! into a turn Claude Code started by itself that the next turn meets; none is written into a
//! run whose failure waits for the cut of its turn too long for the window, so the steer waits for
//! the next turn, never behind the cut. A person's `Send now` is written with Claude Code's `now`
//! mark, and held while Claude Code holds an ask open, since `now` would cancel the open card; a
//! helper's steer waits for its hooks. A review is written as its `code-review` command for the
//! session's next turn only, which Claude Code starts with it once the running turn ends. A steer
//! for a queued run the session's own `/compact` runs first for is written for the turn after the
//! command's, only once the command is written, so Claude Code runs it right after the compaction.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::try_join_all;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::RunOpeningItem;
use sidekicks_provider::driver::native_helpers::HelperMessage;
use sidekicks_provider::driver::ports::{LeadWake, MessageReceipt};
use sidekicks_provider::driver::run_control::{
    ApplyInterventionResponse, ResumeRunOutcome, SteerPayload, SteerRank, SteerTurnEndedError,
    WaitingMessage,
};
use sidekicks_provider::outbound_text::OutboundText;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{oneshot, watch};

use super::held_steers::ClaudeSteer;
use super::{ClaudeInterventions, ClaudeSteerWriter, applied, no_live_run};
use crate::attachments::compose_claude_attachment_blocks;
use crate::delivery::stream::ClaudeSessionStream;
use crate::hooks::callbacks::answer_claude_request;
use crate::hooks::helper_steers::ClaudeHelperHook;
use crate::run::controls::{ClaudeChoiceSettling, settle_claude_choice};
use crate::run::prompts::unanswered_message;
use crate::run::routes::{ClaudeChildRunRoute, ClaudeRunRoute};
use crate::run::start::{ClaudeCommandCheck, ClaudeDaemonTurnOpening};
use crate::session::controls::{CLAUDE_REVIEW_SKILL_NAME, review_text};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::user_message::{
    ClaudeMessagePriority, ClaudeWriteAttempt, ClaudeWriteDelivery, compose_claude_user_frame,
    unsent_input,
};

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
        let route = start.routes.route_of(run_id);
        if let Some(ClaudeRunRoute::Child(route)) = route {
            let RunOpeningItem::Message {
                content,
                attachments,
                skills,
            } = payload.item
            else {
                return Err(no_live_run(run_id).into());
            };
            let message = WaitingMessage {
                origin: payload.origin,
                id: message_id,
                content,
                attachments,
                skills,
            };
            self.steer_helper(run_id, &route, vec![message], payload.rank)
                .await?;
            return Ok(applied());
        }
        let (session_id, compaction_written) = match route {
            Some(ClaudeRunRoute::Lead { session_id, .. }) => (session_id, None),
            Some(ClaudeRunRoute::Child(_) | ClaudeRunRoute::Apart) => {
                return Err(no_live_run(run_id).into());
            }
            None => match start.routes.compaction_run_of(run_id) {
                Some((session_id, written)) => (session_id, Some(written)),
                None => return Err(no_live_run(run_id).into()),
            },
        };
        let live = start
            .slots
            .live_session(session_id)
            .ok_or_else(|| no_live_run(run_id))?;
        let order = self.steer_order_for(session_id);
        let place = Arc::clone(&order).lock_owned();
        let (place, content, skills, attachment_blocks, review) = match payload.item {
            RunOpeningItem::Message {
                content,
                attachments,
                skills,
            } => {
                ClaudeCommandCheck::read(content.as_str(), false)
                    .with_skills(&skills)
                    .check(&live)?;
                let (place, blocks) = futures::join!(
                    place,
                    compose_claude_attachment_blocks(
                        &*start.attachments,
                        &session_id,
                        &attachments
                    )
                );
                let blocks = blocks.map_err(|error| DriverError::Internal(Box::new(error)))?;
                (place, content.as_str().to_owned(), skills, blocks, None)
            }
            RunOpeningItem::Review { target } => {
                ClaudeCommandCheck::Builtin(CLAUDE_REVIEW_SKILL_NAME).check(&live)?;
                let place = place.await;
                let text = review_text(start, session_id, run_id, target)
                    .await?
                    .ok_or(SteerTurnEndedError { run_id })?;
                (place, text.text, Vec::new(), Vec::new(), Some(target))
            }
        };
        // A held steer answers the queue before its frame goes out. Reserve
        // its id here so even a failed release can settle that exact hand.
        let prepared = start.prepare_message(session_id, message_id).await?;
        let steer = ClaudeSteer {
            run_id,
            origin: payload.origin,
            dispatch: prepared.dispatch,
            grant: prepared.grant,
            content,
            skills,
            attachment_blocks,
            // A review never goes into the running turn: it opens the next one as its own.
            rank: if review.is_some() {
                SteerRank::AfterTurn
            } else {
                payload.rank
            },
            review,
        };
        if let Some(written) = compaction_written {
            let written = self
                .writer
                .write_behind_compaction(&live, steer, written)
                .await;
            drop(place);
            return written;
        }
        let asks_closed = if steer.rank == SteerRank::Priority {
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

    /// Hands a message or a continue to a helper. A held tool reads the words as its denial.
    /// Otherwise the next post-tool or stop hook takes them.
    pub(crate) async fn steer_helper(
        &self,
        run_id: RunId,
        route: &ClaudeChildRunRoute,
        messages: Vec<WaitingMessage>,
        rank: SteerRank,
    ) -> Result<ResumeRunOutcome, DriverError> {
        let session_id = route.session_id;
        let agent_id = route.agent_id.as_str();
        let start = &self.writer.start;
        let live = start.live_session(session_id)?;
        let current = start
            .helper_control(&live, run_id, route)
            .ok_or(SteerTurnEndedError { run_id })?;
        let queue = self
            .message_taken
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        // Snapshot the original registration before resolving attachments.
        let recipient = Arc::new(live.bridge_recipient());
        let order = self.steer_order_for(session_id);
        let (_place, resolved) = futures::join!(
            order.lock_owned(),
            try_join_all(messages.into_iter().map(|message| async move {
                let id = message.id;
                HelperMessage::resolve(&*start.attachments, &session_id, message)
                    .await
                    .map(|message| (id, message))
            }))
        );
        let resolved = resolved?;
        let (resumed, waiting) = {
            let mut pauses = lock(&self.pauses);
            let mut steers = lock(&self.helper_steers);
            if !current() || pauses.helper_stop_reason(&session_id, agent_id).is_some() {
                return Err(SteerTurnEndedError { run_id }.into());
            }
            // Check the queue order under the same lock as a competing hook claim.
            // An earlier batch may have left the waiting list during attachment reads.
            let mut messages = Vec::with_capacity(resolved.len());
            for (id, mut message) in resolved {
                let hand = Arc::clone(queue).helper_hand(session_id, run_id, id)?;
                let recipient = Arc::clone(&recipient);
                let current = Arc::clone(&current);
                message.bind_hand(hand, move |grant| current() && recipient(grant));
                messages.push(message);
            }
            let words = steers.push(route, run_id, messages, rank).words();
            let resumed = pauses.resume_helper(&session_id, agent_id, words.as_deref());
            let waiting = if resumed.released.is_empty() {
                None
            } else {
                steers.claim(session_id, agent_id)
            };
            (resumed, waiting)
        };
        let mut lost = resumed.had_lost_hold;
        if let Some(messages) = waiting {
            let mut waiting = Some(messages);
            let stream = start.streams.get(session_id);
            // Only the first released callback carries the steer. Never acknowledge or retry
            // the words on the strength of another tool's denial.
            for callback in resumed.released {
                if let Some(stream) = &stream {
                    stream.forget_helper_call_of_request(&callback.request_id.wire);
                }
                let delivered = if let Some(messages) = waiting.take() {
                    ClaudeHelperHook::Held
                        .write(&live, callback.request_id, messages)
                        .await
                } else {
                    answer_claude_request(
                        &*live.channel,
                        &session_id,
                        &live.admitted_provider_account_id(),
                        callback.request_id,
                        &callback.answer,
                    )
                    .await
                };
                lost |= !delivered;
            }
        }
        Ok(ResumeRunOutcome { is_hold_lost: lost })
    }

    fn steer_order_for(&self, session_id: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.steer_order).entry(session_id).or_default())
    }
}

impl ClaudeSteerWriter {
    // Writes the rows a `Send now` held once the open asks close, in order, the first with its
    // `now` mark, after any steer already writing and outside every undo's and compaction's hold
    // on the session's lead, since a row may open the lead's next turn. Account for unwritten
    // rows when the process ends first or the queue cannot take its hold.
    fn release_held_on_close(
        &self,
        live: Arc<LiveClaudeSession>,
        hold: u64,
        closed: oneshot::Receiver<()>,
        order: Arc<tokio::sync::Mutex<()>>,
    ) {
        let writer = self.clone();
        tokio::spawn(async move {
            let session_id = live.session_id;
            if closed.await.is_err() {
                let place = order.lock_owned().await;
                writer.finish_unwritten(session_id, hold, MessageReceipt::Returned);
                drop(place);
                return;
            }
            let release = async {
                let place = order.lock_owned().await;
                let rows = lock(&writer.held).take_released(session_id, hold);
                writer.write_released(&live, rows, true).await;
                drop(place);
            };
            let Some(runner) = writer.start.lead_free_runs.port() else {
                release.await;
                return;
            };
            if let Err(error) = runner
                .run_with_lead_free(
                    session_id,
                    LeadWake::IfNeeded,
                    Box::new(|_| release.boxed()),
                )
                .await
            {
                writer.finish_unwritten(session_id, hold, MessageReceipt::Refused);
                tracing::warn!(
                    %session_id,
                    error = &*error as &(dyn std::error::Error + 'static),
                    "the steers a `Send now` held could not be written"
                );
            }
        });
    }

    fn finish_unwritten(&self, session_id: SessionId, hold: u64, receipt: MessageReceipt) {
        let rows = lock(&self.held).take_released(session_id, hold);
        if let Some(listener) = self.start.restarts.ports.message_taken.port() {
            for row in rows {
                listener.message_receipt(session_id, row.dispatch, receipt);
            }
        }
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
        let mut remaining = rows.into_iter().enumerate();
        while let Some((index, mut row)) = remaining.next() {
            let priority = row.rank == SteerRank::Priority;
            if priority && (!keeps_priority || index > 0) {
                row.rank = SteerRank::NextStep;
            }
            let dispatch = row.dispatch;
            let written = match self.write_steer(live, row.clone()).await {
                // No caller can take the row back for the run's next turn, so it opens one.
                Err(DriverError::SteerTurnEnded(_)) => self.send_as_next_turn(live, row).await,
                written => written.map(drop),
            };
            if let Err(error) = written {
                tracing::warn!(
                    session_id = %live.session_id,
                    message_id = %dispatch.item_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a held Claude Code steer could not be written"
                );
                let uncertain = matches!(error, DriverError::Unanswered(_));
                let receipt = if uncertain {
                    MessageReceipt::Unanswered { priority }
                } else {
                    MessageReceipt::Refused
                };
                if let Some(listener) = self.start.restarts.ports.message_taken.port() {
                    listener.message_receipt(live.session_id, dispatch, receipt);
                    if uncertain && priority {
                        for (_, waiting) in remaining {
                            listener.message_receipt(
                                live.session_id,
                                waiting.dispatch,
                                MessageReceipt::Returned,
                            );
                        }
                        break;
                    }
                }
            }
        }
    }

    // Writes one steer into its run's turn, or, when settling the choice the run was held on ended
    // the run, for the session's next turn, which Claude Code starts with it ahead of a job that
    // comes due meanwhile.
    pub(super) async fn write_steer(
        &self,
        live: &Arc<LiveClaudeSession>,
        steer: ClaudeSteer,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let start = &self.start;
        let session_id = live.session_id;
        let stream = start.streams.get(session_id);
        let has_ended_run = settle_claude_choice(
            &self.dialogs,
            live,
            steer.run_id,
            ClaudeChoiceSettling::QueuedMessage,
        )
        .await?;
        let steer = if has_ended_run {
            ClaudeSteer {
                rank: SteerRank::AfterTurn,
                ..steer
            }
        } else {
            // The run's turn may have ended while the steer waited for its place and its files; an
            // idle process would start a turn of its own with it, and a run whose turn did not fit
            // the window is being cut out of the conversation.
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
            steer
        };
        self.write_frame(live, stream, steer).await
    }

    // Writes a steer for a queued run the session's own `/compact` runs first for, which has no
    // route, for the turn after the command's: once `written` reads the command written, so Claude
    // Code runs it right after the compaction. One whose compaction ended first, or never wrote
    // the command, is refused as a steer whose turn ended, and waits for the run's own start.
    async fn write_behind_compaction(
        &self,
        live: &Arc<LiveClaudeSession>,
        steer: ClaudeSteer,
        mut written: watch::Receiver<bool>,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let run_id = steer.run_id;
        let is_written = written.wait_for(|is_written| *is_written).await.is_ok();
        if !is_written || self.start.routes.compaction_run_of(run_id).is_none() {
            return Err(SteerTurnEndedError { run_id }.into());
        }
        let stream = self.start.streams.get(live.session_id);
        let steer = ClaudeSteer {
            rank: SteerRank::AfterTurn,
            ..steer
        };
        self.write_frame(live, stream, steer).await
    }

    // Writes one steer's frame at its rank, recorded first, since Claude Code may report it taken
    // before the write answers; a write that never left is dropped again.
    async fn write_frame(
        &self,
        live: &Arc<LiveClaudeSession>,
        stream: Option<Arc<ClaudeSessionStream>>,
        steer: ClaudeSteer,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let start = &self.start;
        let session_id = live.session_id;
        let dispatch = steer.dispatch;
        if !start.is_live(live) {
            return Err(SteerTurnEndedError {
                run_id: steer.run_id,
            }
            .into());
        }
        let command = ClaudeCommandCheck::read(&steer.content, steer.review.is_some())
            .with_skills(&steer.skills);
        command.check(live)?;
        let message_uuid = dispatch.provider_id.to_string();
        if let (SteerRank::Priority, Some(stream)) = (steer.rank, &stream) {
            stream.mark_now_steer(&message_uuid);
        }
        // Recorded before the write, since Claude Code may report it taken first; a message for
        // the next turn keeps no run going, as the turn it starts is a run of its own.
        {
            let mut prompts = lock(&start.prompts);
            prompts.bind_dispatch(session_id, dispatch);
            match (steer.rank, steer.review) {
                (SteerRank::AfterTurn, Some(target)) => {
                    prompts.record_review_for_next_turn(session_id, &message_uuid, target);
                }
                (SteerRank::AfterTurn, None) => {
                    prompts.record_written_for_next_turn(session_id, &message_uuid);
                }
                (SteerRank::Priority | SteerRank::NextStep, _) => {
                    prompts.record_written(session_id, steer.run_id, &message_uuid, true);
                }
            }
        }
        let mut frame = compose_claude_user_frame(
            &OutboundText {
                text: steer.content,
                origin: steer.origin,
            },
            message_uuid.clone(),
            steer.attachment_blocks,
        );
        // An after-turn message can also follow a compaction or a choice
        // that has already ended its run. Neither has a lead turn to bind.
        let run = (!matches!(steer.rank, SteerRank::AfterTurn)
            || start.routes.lead_run_on(session_id).is_some())
        .then_some(steer.run_id);
        frame.continuation = command.guard(start, live, run, |_| {});
        start.guard_bridge(live, &mut frame, steer.grant.as_slice());
        frame.priority = match steer.rank {
            SteerRank::Priority => Some(ClaudeMessagePriority::Now),
            SteerRank::NextStep => None,
            SteerRank::AfterTurn => Some(ClaudeMessagePriority::Later),
        };
        match start.write_follow_up(live, frame).await {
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
                Err(unsent_input(cause))
            }
            ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Indeterminate,
                cause,
            } => Err(unanswered_message(cause)),
        }
    }

    // Sends a steer as the session's next turn, its own run; a start refused while the ended run's
    // turn is still held, its end not yet written, tries once more after the turn changes. A start
    // that meets a turn Claude Code started by itself, other than the ended run's, steers it into
    // that turn's run instead, as Claude Code alone takes a message written during its turn; a
    // `Send now` keeps its `now` mark there, as asked. A review is recorded as one first, so its
    // turn's start begins it, and forgotten where nothing took it.
    async fn send_as_next_turn(
        &self,
        live: &Arc<LiveClaudeSession>,
        steer: ClaudeSteer,
    ) -> Result<(), DriverError> {
        let start = &self.start;
        let session_id = live.session_id;
        let dispatch = steer.dispatch;
        let message_uuid = dispatch.provider_id.to_string();
        {
            let mut prompts = lock(&start.prompts);
            prompts.bind_dispatch(session_id, dispatch);
            if let Some(target) = steer.review {
                prompts.record_review_opening(session_id, &message_uuid, target);
            }
        }
        let sent = self.send_as_next_turn_recorded(live, steer).await;
        if sent
            .as_ref()
            .is_err_and(|error| !matches!(error, DriverError::Unanswered(_)))
        {
            lock(&start.prompts).record_dropped(session_id, &message_uuid);
        }
        sent
    }

    // Sends a steer as the session's next turn, as `send_as_next_turn` says.
    async fn send_as_next_turn_recorded(
        &self,
        live: &Arc<LiveClaudeSession>,
        steer: ClaudeSteer,
    ) -> Result<(), DriverError> {
        let start = &self.start;
        let session_id = live.session_id;
        let sending = &steer;
        let claude_code_run = start
            .retry_after_turn_change(session_id, move || async move {
                let text = OutboundText {
                    text: sending.content.clone(),
                    origin: sending.origin,
                };
                let message_id = sending.dispatch.provider_id.to_string();
                let opening = if sending.review.is_some() {
                    ClaudeDaemonTurnOpening::Command {
                        check: ClaudeCommandCheck::Builtin(CLAUDE_REVIEW_SKILL_NAME),
                        text,
                        message_id,
                    }
                } else {
                    ClaudeDaemonTurnOpening::Text {
                        grant: sending.grant.clone(),
                        text,
                        message_id,
                        attachment_blocks: sending.attachment_blocks.clone(),
                    }
                };
                let started = start.start_daemon_turn(session_id, opening).await;
                let Err(refusal) = started else {
                    return Ok(None);
                };
                let claude_code_run = start.find_claude_code_turn_run(session_id, &refusal).await;
                claude_code_run
                    .filter(|run| run.run_id != sending.run_id)
                    .map(|run| Some(run.run_id))
                    .ok_or(refusal)
            })
            .await?;
        let Some(run_id) = claude_code_run else {
            return Ok(());
        };
        // Settling a choice that run is held on may end it in turn, which sends the steer on.
        Box::pin(self.write_steer(live, ClaudeSteer { run_id, ..steer })).await?;
        Ok(())
    }
}
