//! Words the daemon writes to a session's lead: a steer into the turn running, or the session's
//! own run opened with them while no run holds its turn, tried once more after the turn changes
//! where the start found it held. A start that meets a turn Claude Code started by itself steers
//! the words into that turn's run instead.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::session_control::ContinueReceipt;
use sidekicks_provider::driver::session_control::held_run_continue::ContinueDispatch;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_std::mutex_lock::lock;

use crate::run::controls::ClaudeRunControls;
use crate::run::routes::continuation::ClaudeContinuationOpening;
use crate::run::start::{
    ClaudeCommandCheck, ClaudeDaemonTurnOpening, ClaudeNarrationTarget, claude_session_unavailable,
};
use crate::session::errors::{ClaudeSessionUnavailableReason, record_unheard_claude_failure};
use crate::session::establishment::resume::{ClaudeHeldLead, submitted_continue};
use crate::session::transport::user_message::{
    ClaudeContinueWrite, ClaudeWriteDelivery, compose_claude_user_frame,
};

impl ClaudeRunControls {
    /// Resume an interrupted lead or open its next turn after a pause. Only
    /// the exact process and account checked at resume can receive the input.
    /// A terminal refusal undoes this hold, including after a successful flush.
    pub(crate) async fn continue_held_lead(
        &self,
        turn: ClaudeHeldLead,
    ) -> Result<Option<ContinueReceipt>, DriverError> {
        let ClaudeHeldLead {
            live,
            account,
            run,
            open,
            answers,
            dispatch,
        } = turn;
        let session_id = live.session_id;
        let run_id = run.run_id;
        let unavailable = |reason| {
            DriverError::from(claude_session_unavailable(reason, session_id, Some(run_id)))
        };
        let absent = || unavailable(ClaudeSessionUnavailableReason::NoLiveSession);
        let stream = self.start.streams.get(session_id).ok_or_else(absent)?;
        let matches = || {
            self.start.is_live(&live)
                && stream
                    .account()
                    .admission()
                    .is_some_and(|(_, current)| current.ptr_eq(&account))
        };
        if !matches() {
            return Err(absent());
        }
        let is_steer = open.is_some();
        let uuid = mint_uuid_v7().to_string();
        let evidence = dispatch.as_ref().map(ContinueDispatch::admission);
        let opening =
            (!is_steer).then(|| Arc::new(ClaudeContinuationOpening::new(&uuid, evidence.clone())));
        let mut reservation = self
            .start
            .hold_after_claude_code_opening(session_id, || {
                if !matches() {
                    return Err(crate::run::routes::TurnHeld);
                }
                self.start
                    .routes
                    .hold_continue(session_id, &run, opening.clone())
            })
            .await
            .map_err(|_held| unavailable(ClaudeSessionUnavailableReason::SessionTurnInFlight))?;
        if !matches() || !reservation.is_current() {
            return Err(absent());
        }
        let before = Arc::new(std::sync::Mutex::new(open.map(|turn| {
            (
                turn.turn_number,
                stream.continue_turn(&run, turn.turn_number, turn.provider_turn_id),
            )
        })));
        let mut frame = compose_claude_user_frame(
            &OutboundText {
                text: answers,
                origin: OutboundTextOrigin::SystemNarration,
            },
            uuid.clone(),
            Vec::new(),
        );
        // Losing an acknowledgement is not proof of refusal. After handoff
        // only the writer's Unsent or the provider's exact drop can undo it.
        reservation.installed();
        let reservation = Arc::new(reservation);
        let rollback = {
            let hold = Arc::clone(&reservation);
            let stream = Arc::downgrade(&stream);
            let owner = Arc::downgrade(&live);
            let restarts = Arc::downgrade(&self.start.restarts);
            let before = Arc::clone(&before);
            Box::new(move || {
                if !hold.is_current() {
                    return;
                }
                if let Some(stream) = stream.upgrade()
                    && let Some((number, prior)) = lock(&before).take()
                {
                    stream.restore_turn(&run, number, prior);
                }
                hold.release();
                if let (Some(live), Some(restarts)) = (owner.upgrade(), restarts.upgrade()) {
                    restarts.start_moves_waiting_for_turn(&live);
                }
            })
        };
        {
            let mut prompts = lock(&self.start.prompts);
            if !is_steer {
                prompts.record_daemon_opening(session_id, &uuid);
            }
            prompts.bind_continue(&stream, &uuid, dispatch.as_ref(), opening, rollback);
        }
        let start = self.start.clone();
        let prompts = Arc::clone(&self.start.prompts);
        let owner = Arc::downgrade(&live);
        frame.continuation = Some(ClaudeContinueWrite::new(
            dispatch,
            move || {
                account.upgrade().is_some()
                    && reservation.is_current()
                    && owner.upgrade().is_some_and(|live| start.is_live(&live))
            },
            move |sent| {
                if sent {
                    if let Some((_, prior)) = lock(&before).as_mut() {
                        stream.confirm_continued_turn(prior);
                    }
                } else {
                    let (_, rollback) = lock(&prompts).drop_input(session_id, &uuid);
                    if let Some(rollback) = rollback {
                        rollback();
                    }
                }
            },
        ));
        let written = self.write_message(&live, run_id, frame, is_steer).await;
        // Never wait under the queue's transition for a later provider frame.
        if let Err(failure) = written {
            if failure.delivery == ClaudeWriteDelivery::Unsent {
                return Err(failure.into());
            }
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the held lead's answers, which Claude Code may still take,",
                &failure.error,
            );
        }
        Ok(submitted_continue(run_id, evidence.as_ref()))
    }

    /// Writes `text` under `message_uuid` into the lead's running turn as a steer, or starts the
    /// session's own run with it while no run holds its turn. A start refused because the turn is
    /// held waits, within the request deadline, for the turn's next change and writes once more.
    /// A command for an independent agent may only steer that agent's existing run.
    /// Fails `NoLiveSession`, `SessionTurnInFlight` when the turn does not change in time or is
    /// still held after that one change, and as the write or the start fails.
    pub(crate) async fn write_to_lead(
        &self,
        session_id: SessionId,
        text: OutboundText,
        message_uuid: String,
        command: Option<(&'static str, Option<AgentId>)>,
    ) -> Result<(), DriverError> {
        self.start
            .retry_after_turn_change(session_id, move || {
                self.write_to_lead_once(
                    session_id,
                    text.clone(),
                    message_uuid.clone(),
                    None,
                    command,
                )
            })
            .await
    }

    /// One try of [`Self::write_to_lead`]: a steer into the turn running, else the session's own
    /// run, which a narration opens only on its original process, refusing `NoLiveSession`
    /// otherwise; a run that gives way to a turn Claude Code started by itself leaves the steer to
    /// that turn's run. Fails as `write_to_lead` does, with no wait but for that turn's opening.
    pub(super) async fn write_to_lead_once(
        &self,
        session_id: SessionId,
        text: OutboundText,
        message_uuid: String,
        target: Option<ClaudeNarrationTarget>,
        command: Option<(&'static str, Option<AgentId>)>,
    ) -> Result<(), DriverError> {
        let independent = command.and_then(|(_, agent)| agent);
        let lead = if let Some(lead) = self.start.routes.lead_run_on(session_id) {
            lead
        } else {
            if independent.is_some() {
                return Err(session_process_unavailable(session_id).into());
            }
            let opening = if let Some(target) = target.clone() {
                ClaudeDaemonTurnOpening::Narration {
                    target,
                    text: text.clone(),
                    message_id: message_uuid.clone(),
                }
            } else if let Some((name, _)) = command {
                ClaudeDaemonTurnOpening::Command {
                    name,
                    text: text.clone(),
                    message_id: message_uuid.clone(),
                }
            } else {
                ClaudeDaemonTurnOpening::Text {
                    grant: None,
                    text: text.clone(),
                    message_id: message_uuid.clone(),
                    attachment_blocks: Vec::new(),
                }
            };
            let Err(refusal) = self.start.start_daemon_turn(session_id, opening).await else {
                return Ok(());
            };
            if target
                .as_ref()
                .and_then(|target| target.approval.as_ref())
                .is_some_and(|receipt| receipt.attempted())
            {
                return Err(refusal);
            }
            let claude_code_run = self
                .start
                .find_claude_code_turn_run(session_id, &refusal)
                .await;
            claude_code_run.ok_or(refusal)?
        };
        self.steer_lead(session_id, lead, &text, message_uuid, target, command)
            .await
    }

    /// Write to the exact running turn, without opening a replacement if it ends.
    pub(super) async fn steer_lead(
        &self,
        session_id: SessionId,
        lead: crate::run::routes::ClaudeBoundRun,
        text: &OutboundText,
        message_uuid: String,
        target: Option<ClaudeNarrationTarget>,
        command: Option<(&'static str, Option<AgentId>)>,
    ) -> Result<(), DriverError> {
        let independent = command.and_then(|(_, agent)| agent);
        let live = self.start.live_session(session_id)?;
        if independent.is_some_and(|agent| agent != live.agent_id) {
            return Err(session_process_unavailable(session_id).into());
        }
        let mut frame = compose_claude_user_frame(text, message_uuid, Vec::new());
        let is_approval = target
            .as_ref()
            .is_some_and(|target| target.approval.is_some());
        if let Some(target) = target {
            let start = self.start.clone();
            let run_id = lead.run_id;
            frame.continuation = Some(ClaudeContinueWrite::new(
                None,
                move || target.owns_turn(&start, session_id, run_id),
                self.settle_guarded_message(session_id, &frame.uuid),
            ));
        } else if let Some((name, _)) = command {
            let required = ClaudeCommandCheck::Builtin(name);
            required.check(&live)?;
            frame.continuation = required.guard(
                &self.start,
                &live,
                Some(lead.run_id),
                self.settle_guarded_message(session_id, &frame.uuid),
            );
        }
        self.write_message(&live, lead.run_id, frame, true)
            .await
            .map_err(|failure| {
                if is_approval && failure.delivery == ClaudeWriteDelivery::Indeterminate {
                    crate::run::prompts::unanswered_message(failure.error)
                } else {
                    failure.into()
                }
            })
    }

    // A guarded write can settle after its caller stopped waiting. Only the
    // writer knows whether to undo the prompt and its carried turn.
    pub(super) fn settle_guarded_message(
        &self,
        session_id: SessionId,
        uuid: &str,
    ) -> impl FnOnce(bool) + Send + use<> {
        let prompts = Arc::clone(&self.start.prompts);
        let uuid = uuid.to_owned();
        let stream = self.start.streams.get(session_id);
        move |sent| {
            if !sent
                && let Some(run) = lock(&prompts).record_dropped(session_id, &uuid)
                && let Some(stream) = stream
            {
                stream.release_carried_turn(run);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
    use tokio::task::JoinHandle;

    use crate::session::errors::{
        ClaudeSessionUnavailableReason::SessionTurnInFlight, is_unavailable_for,
    };
    use crate::session::scripted::{ScriptedSession, settle};

    // Writes to the lead of a session whose last run released its turn and on whose turn the run
    // engine refuses the next `held` daemon turns, in a task of its own, answering the write's
    // task and its message's uuid.
    async fn write_while_held(
        held: usize,
    ) -> (
        Arc<ScriptedSession>,
        JoinHandle<Result<(), DriverError>>,
        String,
    ) {
        let session = Arc::new(ScriptedSession::new().await);
        let last_run = session.hold_lead_turn("lead");
        session.start.routes.unbind_run(last_run);
        session.engine.refuse_next_daemon_turns_held(held);
        let message_uuid = mint_uuid_v7().to_string();
        let writing = {
            let session = Arc::clone(&session);
            let message_uuid = message_uuid.clone();
            tokio::spawn(async move {
                let text = OutboundText {
                    text: "The user stopped `sleep 100`.".to_owned(),
                    origin: OutboundTextOrigin::SystemNarration,
                };
                session
                    .parts
                    .run_controls
                    .write_to_lead(session.session_id, text, message_uuid, None)
                    .await
            })
        };
        settle().await;
        assert!(
            !writing.is_finished(),
            "a start refused for a held turn waits for the turn to change"
        );
        assert_eq!(session.engine.first_daemon_turn_run(), None);
        (session, writing, message_uuid)
    }

    // Killed by surfacing the first held refusal, by trying again before the turn changed (the
    // second start would open the run before the end is noted), by mapping the engine's held
    // refusal to an internal failure, which the retry does not read as held, and by a wait with no
    // deadline, which leaves a write whose turn never changes unanswered.
    #[tokio::test(start_paused = true)]
    async fn a_write_refused_for_a_held_turn_tries_once_more_after_the_run_end_is_noted() {
        let (session, writing, message_uuid) = write_while_held(1).await;
        session.start.routes.note_turn_freed(session.session_id);
        writing
            .await
            .expect("the write's task ends")
            .expect("the second try opens the session's run");
        assert!(session.engine.first_daemon_turn_run().is_some());
        let frames = session.channel.user_frames();
        assert_eq!(frames.len(), 1, "one user frame is written: {frames:?}");
        assert_eq!(frames[0]["uuid"], message_uuid.as_str());

        let (session, writing, _) = write_while_held(2).await;
        session.start.routes.note_turn_freed(session.session_id);
        let refused = writing
            .await
            .expect("the write's task ends")
            .expect_err("a turn still held after one change refuses the write");
        assert!(is_unavailable_for(&refused, SessionTurnInFlight));
        assert_eq!(session.engine.first_daemon_turn_run(), None);
        assert_eq!(
            session.channel.user_frames(),
            Vec::<serde_json::Value>::new()
        );

        let (session, writing, _) = write_while_held(1).await;
        let unchanged = writing
            .await
            .expect("the write's task ends")
            .expect_err("a turn that never changes refuses the write at the deadline");
        assert!(is_unavailable_for(&unchanged, SessionTurnInFlight));
        assert_eq!(session.engine.first_daemon_turn_run(), None);
    }
}
