//! A session's life on Claude Code: its resume and restart, a fork or a cut of its
//! conversation, a move to a new build, its close and the daemon's stop, its name, the purge of
//! its conversations, and the messages its process took.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, run_until};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::record_reading::{ReadRecordParams, RecordReading};
use sidekicks_provider::driver::rewind::{
    RewindConversationParams, RewindConversationResult, RewindTargetPresence,
};
use sidekicks_provider::driver::run_control::{FindTakenMessagesParams, TakenMessages};
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, DriverResumeResult, MoveSessionToForkParams, MoveSessionToForkResult,
    NameSessionParams, ProviderBuildChange, PurgeSessionParams, ResumeSessionParams,
    SessionCloseCause,
};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_std::mutex_lock::lock;
use tokio::time::{Instant, timeout_at};

use super::held_calls::{HELD_TASK_STOP_BOUND, stop_held_tasks};
use super::{ClaudeDriver, ClaudeSessionParts, internal};
use crate::delivery::mcp_tasks::restore::ClaudeHeldCallSettle;
use crate::run::rewind::ClaudeRewindTarget;
use crate::run::rewind::fork::ClaudeForkRestart;
use crate::session::conversation_file::{
    find_claude_conversation_file, find_claude_taken_messages,
};
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::ClaudeResumeAnswer;
use crate::session::establishment::resume::ClaudeResumedConversation;
use crate::session::naming::{
    has_claude_title, name_claude_session, stored_claude_conversation,
    tell_live_claude_session_name,
};
use crate::session::purge::{ClaudePurgePlace, purge_claude_conversations};
use crate::session::restart::ClaudeSessionStanding;
use crate::session::restart::ended_process::{ClaudeEndedConversation, ended_conversation_of};
use crate::session::slots::{ClaudeCloseStart, ClaudeRestSlot, ClaudeSlotClose};
use crate::session::state::{ClaudeSlotSettled, LiveClaudeSession};

/// A session's close once what it held besides its process is forgotten: its process's slot, the
/// close's once no transition holds it, and the conversation its settle at rest reads.
struct ClaudeSessionClose {
    session_id: SessionId,
    cause: SessionCloseCause,
    conversation: Option<ClaudeEndedConversation>,
    slot: Option<ClaudeSlotClose>,
}

impl ClaudeDriver {
    async fn record_file(&self, session_id: SessionId) -> Result<PathBuf, DriverError> {
        let missing = || {
            DriverError::Internal(
                format!("no Claude Code conversation of session {session_id} is known").into(),
            )
        };
        let (folder, handle) = if let Some(known) = self.last_conversation(session_id) {
            (
                known.host_config_folder().ok_or_else(missing)?,
                known.provider_session_id,
            )
        } else {
            // After a daemon restart a file read needs neither sign-in nor a surviving worktree.
            let leg = self
                .read_session_leg(session_id)
                .await?
                .ok_or_else(missing)?;
            let handle = leg.resume_handle.ok_or_else(missing)?;
            let guest = self.sources.session_files_guest(session_id).await?;
            let recorded = read_claude_conversation_home(&leg.runtime_metadata);
            let folder = match (guest, recorded) {
                (Some(guest), Some(path)) => guest.host_path(&path),
                (None, Some(path)) if path.is_absolute() => path,
                (guest, _) => {
                    let data = guest.as_ref().map_or_else(
                        || self.sources.data_folder.clone(),
                        |guest| guest.host_path(&guest.data),
                    );
                    home_path(&data, &leg.spawn_config.provider_account_id)
                }
            };
            (folder, handle)
        };
        find_claude_conversation_file(&folder, &handle)
            .await
            .map_err(internal)?
            .ok_or_else(|| {
                DriverError::Internal(
                    format!("the Claude Code conversation {handle} has no file").into(),
                )
            })
    }

    /// Reads the active record on the process that just resumed this conversation.
    pub(crate) async fn read_record_after(
        &self,
        params: ReadRecordParams,
    ) -> Result<RecordReading, DriverError> {
        let mut file = self.record_file(params.session_id).await?;
        if let Some(helper) = &params.subagent_id {
            let id = helper.as_str();
            if id.contains(['/', '\\']) {
                return Err(DriverError::Internal(
                    "invalid helper conversation id".into(),
                ));
            }
            file = file
                .with_extension("")
                .join("subagents")
                .join(format!("agent-{id}.jsonl"));
        }
        crate::session::conversation_file::record::read_claude_record_after(
            &file,
            params,
            &self.shell_lines,
        )
        .await
    }

    /// Resumes a session's conversation in a fresh process, every failure on the `Failed` arm and
    /// a resume whose runs in progress all wait on the person, are pausing, or stop on the
    /// `Deferred` one; a live process that answers it is sent the person's answers on the held
    /// lead's turn, and a process it started drops the session's crash marks. Fails as that send
    /// fails.
    pub(crate) async fn resume_session(
        &self,
        params: ResumeSessionParams,
    ) -> Result<DriverResumeResult, DriverError> {
        let parts = self.parts()?;
        let session_id = params.session_id;
        let answer = parts
            .establishment
            .resume(params, ClaudeResumedConversation::Kept)
            .await?;
        if answer.has_started_process {
            parts.restarts.forget_crash_marks(session_id);
        }
        self.send_held_lead_answers(session_id, answer).await
    }

    /// The restart of a session whose process stayed down, by the person or by the next send
    /// after a crash loop: its crash window and any restart still waiting are dropped, it resumes,
    /// and the person is told it runs again only when a process started where a crash ended its
    /// turn or its crash loop stopped it, not when a live one answered it or every run in progress
    /// waits on the person, is pausing, or stops.
    pub(crate) async fn restart_session(
        &self,
        params: ResumeSessionParams,
    ) -> Result<DriverResumeResult, DriverError> {
        let parts = self.parts()?;
        let session_id = params.session_id;
        parts.restarts.clear_crash_window(session_id);
        // A resume the daemon could not yet take leaves no crash loop behind either.
        let answer = match parts
            .establishment
            .resume(params, ClaudeResumedConversation::Kept)
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                parts.restarts.forget_crash_marks(session_id);
                return Err(error);
            }
        };
        if answer.has_started_process {
            parts.restarts.report_restarted(session_id).await;
        }
        // A restart that failed for a cause other than its process ending leaves no crash loop
        // behind, so the session reads down and the failure answers as itself.
        let is_failed = matches!(answer.result, DriverResumeResult::Failed { .. });
        if is_failed && !answer.has_process_ended {
            parts.restarts.forget_crash_marks(session_id);
        }
        self.send_held_lead_answers(session_id, answer).await
    }

    // `answer`'s result, once the live process it answered on is sent the person's answers on the
    // held lead's turn it names, where it names one. Fails as that send fails.
    async fn send_held_lead_answers(
        &self,
        session_id: SessionId,
        answer: ClaudeResumeAnswer,
    ) -> Result<DriverResumeResult, DriverError> {
        if let Some((turn, answers)) = answer.live_turn_to_continue {
            self.parts()?
                .run_controls
                .continue_held_lead(session_id, turn, answers)
                .await?;
        }
        Ok(answer.result)
    }

    /// Where the session's process stands: a live process is `Live`; a restart waiting out its
    /// crash wait, a relaunch or a fork's bring-up is `Restarting`; one its crash loop stopped is
    /// `StoppedAfterCrashLoop`; anything else is `Down`. A read of the driver's own tables.
    pub(crate) fn session_process_state(&self, session_id: SessionId) -> SessionProcessState {
        let Some(parts) = self.composed_parts() else {
            return SessionProcessState::Down;
        };
        match parts.restarts.standing(session_id) {
            ClaudeSessionStanding::Live(_) => SessionProcessState::Live,
            ClaudeSessionStanding::Held { .. } | ClaudeSessionStanding::Settling(_) => {
                SessionProcessState::Restarting
            }
            ClaudeSessionStanding::Down if parts.restarts.is_crash_looped(session_id) => {
                SessionProcessState::StoppedAfterCrashLoop
            }
            ClaudeSessionStanding::Down => SessionProcessState::Down,
        }
    }

    /// Moves the session onto a fork of its conversation; see the establishment's fork.
    pub(crate) async fn move_session_to_fork(
        &self,
        params: MoveSessionToForkParams,
    ) -> Result<MoveSessionToForkResult, DriverError> {
        let parts = self.parts()?;
        let predecessor = parts.run_start.live_session(params.session_id)?;
        parts.establishment.fork(params, predecessor).await
    }

    /// Cuts the live conversation before the person's message, in place, or on a fork Claude Code
    /// restarts on where the person agreed, and reads the session's context again once a cut in
    /// place landed.
    pub(crate) async fn rewind_conversation(
        &self,
        params: RewindConversationParams,
    ) -> Result<RewindConversationResult, DriverError> {
        let parts = self.parts()?;
        let live = parts.run_start.live_session(params.session_id)?;
        let restart = ClaudeForkRestart {
            restarts: &parts.restarts,
            agent_sdk: &self.agent_sdk,
            spawner: &self.sources.spawner,
        };
        let result = parts.cuts.rewind(&live, &params, restart).await?;
        // A landed cut lets the turn's hold go with no turn's settlement after it, and leaves the
        // conversation shorter, so its context is read again; a fork's process is a new one,
        // which reads its own.
        if matches!(result, RewindConversationResult::Applied { fork: None }) {
            parts.restarts.start_moves_waiting_for_turn(&live);
            parts
                .establishment
                .task_services
                .context_readings
                .request_read(&live, None);
        }
        Ok(result)
    }

    /// Checks whether Claude Code still holds the first message past the requested boundary.
    pub(crate) async fn read_rewind_target(
        &self,
        params: RewindConversationParams,
    ) -> Result<RewindTargetPresence, DriverError> {
        let parts = self.parts()?;
        let live = parts.run_start.live_session(params.session_id)?;
        ClaudeRewindTarget::resolve(&live, &params, &self.sources.spawner, &self.agent_sdk)
            .await?
            .presence(&live)
            .await
    }

    /// Brings the driver's own state to a cut Claude Code already made, as the cuts' adopt does,
    /// and reads the session's context again.
    pub(crate) async fn adopt_conversation_rewind(
        &self,
        params: RewindConversationParams,
    ) -> Result<(), DriverError> {
        let parts = self.parts()?;
        let live = parts.run_start.live_session(params.session_id)?;
        parts.cuts.adopt(&live).await?;
        // The adopted cut lets the turn's hold go with no turn's settlement after it, and leaves
        // the conversation shorter, so its context is read again.
        parts.restarts.start_moves_waiting_for_turn(&live);
        parts
            .establishment
            .task_services
            .context_readings
            .request_read(&live, None);
        Ok(())
    }

    /// Moves every live session onto the build that replaced the running one; none is live before
    /// the session pieces are composed.
    pub(crate) async fn move_to_provider_build(
        &self,
        change: ProviderBuildChange,
    ) -> Result<(), DriverError> {
        match self.composed_parts() {
            Some(parts) => parts.restarts.move_to_provider_build(&change).await,
            None => Ok(()),
        }
    }

    /// Closes the session: a restart waiting for it, its idle sleep, its inbox, its controls and
    /// its reviewer's blocks go, then its process is disposed of, after any transition in flight
    /// settles; a person's close first stops each background task of a tool server that outlives
    /// the process, on a session with no process in one resumed for those stops alone. Each run
    /// it still held ends as the daemon's intended close, and the `Allow once` presses its
    /// bindings held are let go. Its held tool-server calls still open then end as the close ends
    /// them, unless the daemon stops; last its command channel is removed. Under `DaemonStop` its
    /// runs and its review are left as they stand, for the stop's own settle.
    pub(crate) async fn close_session(
        &self,
        params: CloseSessionParams,
    ) -> Result<(), DriverError> {
        let session_id = params.session_id;
        let Some(parts) = self.composed_parts() else {
            // No process ran here, but the log may hold calls from before a restart of the daemon.
            self.settle_held_calls_at_rest(
                session_id,
                None,
                ClaudeHeldCallSettle::SessionClose,
                stops_background_tasks(params.cause),
            )
            .await;
            return Ok(());
        };
        self.close_conversation(parts, params).await;
        Ok(())
    }

    /// Closes the scope that owns the conversation, leaving other agents in the session running.
    pub(super) async fn close_conversation(
        &self,
        parts: &ClaudeSessionParts,
        params: CloseSessionParams,
    ) {
        let mut close = begin_session_close(parts, params).await;
        while let Some(settled) = close.take_slot(parts) {
            settled.wait().await;
        }
        if stops_background_tasks(close.cause)
            && let Some(slot) = &close.slot
        {
            stop_surviving_tasks(parts, slot.session(), Instant::now() + HELD_TASK_STOP_BOUND)
                .await;
        }
        self.finish_session_close(parts, close, None).await;
    }

    // Finishes `close` once its slot is the close's or empty: the process's channel closed, by
    // `deadline` where one is given, its routes retired and, unless the daemon stops, each run it
    // held ended as the daemon's intended close; then its held calls settled at rest, a person's
    // close of a session with no process stopping its surviving tasks first, its inbox released
    // and its command channel removed, by `deadline` too. A channel still open at the
    // deadline leaves its process quarantined, and a folder still being removed is left to the
    // next start's sweep.
    async fn finish_session_close(
        &self,
        parts: &ClaudeSessionParts,
        close: ClaudeSessionClose,
        deadline: Option<Instant>,
    ) {
        let ClaudeSessionClose {
            session_id,
            cause,
            conversation,
            slot,
        } = close;
        // A live process's surviving tasks were stopped on it before its channel closed.
        let stops_surviving_tasks = stops_background_tasks(cause) && slot.is_none();
        if let Some(slot) = slot {
            let is_closed = run_until(deadline, slot.close_channel()).await.is_ok();
            if !is_closed {
                tracing::warn!(
                    %session_id,
                    "a Claude Code process had not ended by the stop's deadline, so its session is \
                     left quarantined"
                );
            }
            // Read once the session's task has ended, so a turn Claude Code started by itself
            // while the close drained it is ended too.
            let routes = &parts.establishment.routes;
            let runs = routes.bound_runs_on(session_id);
            // Routes once the channel is closed, so a frame read before it still reaches its run,
            // and no later interrupt aims at a run of the dead process.
            routes.retire_run_routes(session_id);
            routes.forget_session_bindings(session_id);
            lock(&parts.establishment.prompts).forget_session(session_id);
            if parts.establishment.sources.agent.is_none() {
                self.pending_compactions
                    .release_binding(&session_id.to_string());
            }
            // The daemon's stop settles its runs itself, so a run that should resume still can.
            if cause != SessionCloseCause::DaemonStop {
                for run in &runs {
                    if let Err(error) = parts.run_start.engine.end_turn_on_close(run.run_id).await {
                        record_unheard_claude_failure(
                            DriverDiagnosticKind::ProcessReportFailed,
                            session_id,
                            "the run end of a closed session",
                            &*error,
                        );
                    }
                }
            }
            slot.session()
                .release_served_presses(&self.sources.ports.reviewer_denials);
            if is_closed {
                slot.finish();
            }
        }
        // Once no process can be adopted, so a spawn the close waited for leaves no rows behind.
        parts
            .establishment
            .inspector_reads
            .forget_session(session_id);
        // Once the process's own exit settled what it held, so only what that left open is read.
        if parts.establishment.sources.agent.is_none() && !parts.restarts.is_stopped() {
            self.settle_held_calls_at_rest(
                session_id,
                conversation,
                ClaudeHeldCallSettle::SessionClose,
                stops_surviving_tasks,
            )
            .await;
        }
        // Again once the slot is gone, for a bring-up that bound the inbox after the first release.
        parts
            .establishment
            .task_services
            .inboxes
            .release(session_id);
        parts
            .establishment
            .task_services
            .ignored_settings
            .forget_session(session_id);
        if run_until(
            deadline,
            Self::close_command_channel(&parts.establishment.sources.command_channels, session_id),
        )
        .await
        .is_err()
        {
            tracing::warn!(
                %session_id,
                "a Claude Code session's command channel was not removed by the stop's deadline, \
                 so the next start removes its folder"
            );
        }
    }

    // Removes the session's command channel once no process of it runs; a removal that fails is
    // logged, and the close goes on.
    async fn close_command_channel(
        channels: &crate::delivery::commands::ClaudeCommandChannels,
        session_id: SessionId,
    ) {
        if let Err(error) = channels.close(session_id).await {
            tracing::error!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "a closed Claude Code session's command channel could not be removed"
            );
        }
    }

    /// Ends every Claude Code process as the daemon stops, every wait ended by `deadline`, records
    /// each one-turn process's spend, files no exported request once the filings running are done,
    /// and leaves each session's runs for the stop's own settle. A session still coming up or
    /// going down at the deadline is left to the process stop, which ends its process too.
    pub(crate) async fn shutdown(&self, intent: DaemonStopIntent, deadline: Instant) {
        if timeout_at(deadline, self.terminal_plugin.shutdown())
            .await
            .is_err()
        {
            tracing::warn!("a Claude Code plugin command was still ending at shutdown");
        }
        // No exported request is filed from here on, as no stream prices one either.
        if timeout_at(deadline, self.exports.stop()).await.is_err() {
            tracing::warn!(
                "a Claude Code process's exported requests were still being filed at the stop's \
                 deadline"
            );
        }
        let agents = self.agents.bound_runs();
        let closes = agents
            .into_iter()
            .map(|run_id| self.close_agent(run_id, SessionCloseCause::DaemonStop));
        if timeout_at(deadline, join_all(closes)).await.is_err() {
            tracing::warn!("some Claude Code agents were still closing at the stop's deadline");
        }
        let Some(parts) = self.composed_parts() else {
            self.starts.stop_every_process(deadline).await;
            return;
        };
        // No restart starts from here, and every slot reads closing before any process ends.
        parts.restarts.stop();
        parts.establishment.task_services.inboxes.release_all();
        let closes = join_all(parts.slots().session_ids().into_iter().map(|session_id| {
            begin_session_close(
                parts,
                CloseSessionParams {
                    session_id,
                    cause: SessionCloseCause::DaemonStop,
                },
            )
        }))
        .await;
        // Each slot a transition holds is waited out on its own, so one slow bring-up holds back
        // no other session's close.
        let closes: Vec<ClaudeSessionClose> =
            join_all(closes.into_iter().map(|mut close| async move {
                let is_taken = timeout_at(deadline, async {
                    while let Some(settled) = close.take_slot(parts) {
                        settled.wait().await;
                    }
                })
                .await
                .is_ok();
                if !is_taken {
                    tracing::warn!(
                        session_id = %close.session_id,
                        "a Claude Code session was still coming up or going down at the stop's \
                         deadline, so its process is left to the process stop"
                    );
                }
                is_taken.then_some(close)
            }))
            .await
            .into_iter()
            .flatten()
            .collect();
        if intent == DaemonStopIntent::Stop {
            join_all(closes.iter().filter_map(|close| {
                let slot = close.slot.as_ref()?;
                Some(stop_surviving_tasks(parts, slot.session(), deadline))
            }))
            .await;
        }
        self.starts.stop_every_process(deadline).await;
        // A one-turn process stopped with the rest records what it spent before the stop ends.
        if timeout_at(deadline, parts.session_controls.wait_for_recorded_turns())
            .await
            .is_err()
        {
            tracing::warn!(
                "a Claude Code one-turn process's spend was still being recorded at the stop's \
                 deadline"
            );
        }
        join_all(
            closes
                .into_iter()
                .map(|close| self.finish_session_close(parts, close, Some(deadline))),
        )
        .await;
    }

    /// Whether a run started on the session brings a process up: no process is live for it.
    pub(crate) fn starts_process(&self, session_id: SessionId) -> bool {
        self.composed_parts()
            .is_none_or(|parts| parts.slots().live_session(session_id).is_none())
    }

    /// Names the session from its first exchange; see the naming pass. The pass runs on the live
    /// process's account, else, at rest, on the one the session's stored leg ran on; a session that
    /// never ran answers `None`; its one-turn process's spend is recorded and priced as the
    /// session's own. Fails as the session pieces cannot be composed, as the stored leg cannot be
    /// read, and as the pass fails; the daemon registers the pieces' ports before any driver call.
    pub(crate) async fn name_session(
        &self,
        params: NameSessionParams,
    ) -> Result<Option<String>, DriverError> {
        let parts = self.parts()?;
        let live = parts.slots().live_session(params.session_id);
        let account = if let Some(live) = &live {
            live.admitted_provider_account_id()
        } else {
            let Some(leg) = self.read_session_leg(params.session_id).await? else {
                return Ok(None);
            };
            leg.spawn_config.provider_account_id
        };
        name_claude_session(
            live.as_deref(),
            &self.starts,
            &self.sources,
            &parts.session_controls,
            account,
            params,
        )
        .await
    }

    /// Tells Claude Code the session's name, on its live process or in its conversation at rest:
    /// the one its last process here wrote, else the one its stored leg names, which outlives a
    /// restart of the daemon. A restart held or relaunching is waited out first, so the name goes
    /// to the process it brings up; the rename at rest holds the session's slot until its process
    /// ends, so no start of the session resumes the conversation beside it, even where the caller
    /// stops waiting first. A session that never ran has nothing to rename and answers `Ok`. Fails
    /// as the session pieces cannot be composed, as Claude Code refuses the rename or the resume,
    /// as the process cannot start or ends before it answers, and `SessionAlreadyLive` while a
    /// process that refused to die holds the session.
    pub(crate) async fn tell_session_name(
        &self,
        session_id: SessionId,
        name: String,
        is_automatic: bool,
    ) -> Result<(), DriverError> {
        let parts = self.parts()?;
        loop {
            match parts.restarts.standing(session_id) {
                ClaudeSessionStanding::Live(live) => {
                    return tell_live_claude_session_name(&live, name, is_automatic).await;
                }
                ClaudeSessionStanding::Held { left, .. } => {
                    left.wait().await;
                }
                ClaudeSessionStanding::Settling(settled) => {
                    settled.wait().await;
                }
                ClaudeSessionStanding::Down => break,
            }
        }
        // Found before the hold, so a session that never ran holds no slot its create would find.
        let known = match parts.restarts.ended_conversation(session_id) {
            Some(ended) => ended,
            None => match self.stored_conversation(session_id).await? {
                Some(stored) => stored,
                None => return Ok(()),
            },
        };
        let hold = match parts.slots().hold_at_rest(session_id).await? {
            ClaudeRestSlot::Live(live) => {
                return tell_live_claude_session_name(&live, name, is_automatic).await;
            }
            ClaudeRestSlot::Reserved(hold) => hold,
        };
        // Read again under the hold, since a process that ended while it waited wrote last.
        let ended = parts
            .restarts
            .ended_conversation(session_id)
            .unwrap_or(known);
        if is_automatic
            && has_claude_title(
                &ended.spawn_environment,
                ended.guest.as_deref(),
                &ended.provider_session_id,
            )
            .await?
        {
            return Ok(());
        }
        // On a task of its own, so a caller that stops waiting leaves the hold until the process
        // has ended, never giving the slot back while that process may still write.
        let starts = Arc::clone(&self.starts);
        tokio::spawn(async move {
            let renamed = starts.rename_conversation(ended, name).await;
            drop(hold);
            renamed
        })
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .map_err(DriverError::from)
    }

    /// The conversation the session's stored leg names, at rest on the account the leg ran on,
    /// which outlives a restart of the daemon; `None` for a session that never ran or whose leg
    /// names no conversation. Fails as the leg, the session's folder or its stored settings
    /// cannot be read.
    pub(super) async fn stored_conversation(
        &self,
        session_id: SessionId,
    ) -> Result<Option<ClaudeEndedConversation>, DriverError> {
        let Some(leg) = self.read_session_leg(session_id).await? else {
            return Ok(None);
        };
        let Some(handle) = leg.resume_handle else {
            return Ok(None);
        };
        stored_claude_conversation(
            &self.sources,
            session_id,
            leg.spawn_config.provider_account_id,
            handle,
            read_claude_conversation_home(&leg.runtime_metadata).as_deref(),
        )
        .await
        .map(Some)
    }

    /// The messages a process that ended took, read from the conversation it wrote: the live
    /// process's own, which resumed it, else the one the last ended process wrote. Fails as the
    /// file cannot be read, and when the driver knows no conversation of the session.
    pub(crate) async fn find_taken_messages(
        &self,
        params: FindTakenMessagesParams,
    ) -> Result<TakenMessages, DriverError> {
        let session_id = params.session_id;
        let file = self.record_file(session_id).await?;
        let asked: Vec<String> = params
            .message_ids
            .iter()
            .map(|message_id| message_id.text().as_str().to_owned())
            .collect();
        let found = find_claude_taken_messages(&file, &asked)
            .await
            .map_err(internal)?;
        Ok(TakenMessages {
            taken: params
                .message_ids
                .into_iter()
                .filter(|message_id| found.iter().any(|uuid| uuid == message_id.text().as_str()))
                .collect(),
        })
    }

    /// Deletes Claude Code's own copy of each of the session's conversations from the home that
    /// holds it, its command channel removed first and its slot held, once any rename at rest has
    /// ended, until the delete ends; see the conversation purge. A session with no conversation
    /// has nothing to delete. Fails `SessionAlreadyLive` while a process that refused to die holds
    /// the session.
    pub(crate) async fn purge_session(
        &self,
        params: PurgeSessionParams,
    ) -> Result<(), DriverError> {
        let sources = &self.sources;
        let session_id = params.session_id;
        Self::close_command_channel(&sources.command_channels, session_id).await;
        if let Some(parts) = self.composed_parts() {
            parts
                .establishment
                .inspector_reads
                .forget_session(session_id);
        }
        if params.conversations.is_empty() {
            return Ok(());
        }
        // Held across the purge, so no rename at rest resumes the conversation while it goes.
        let hold = match self.composed_parts() {
            Some(parts) => match parts.slots().hold_at_rest(session_id).await? {
                ClaudeRestSlot::Reserved(hold) => Some(hold),
                ClaudeRestSlot::Live(_) => None,
            },
            None => None,
        };
        // Purging must work after account removal or loss of the working folder.
        if let Some(place) = sidekicks_workspace::wsl::distribution_place(params.place.as_ref()) {
            let guest = sidekicks_provider::wsl::account_guest(
                &sources.spawner,
                &sources.command_search,
                &crate::DESCRIPTOR,
                place,
                None,
            )
            .await?;
            return crate::session::distribution::Request::Purge(params)
                .send(&sources.spawner, &guest)
                .await;
        }
        // Claude Code's delete reads no account's settings, and its script names the home itself.
        let environment = sources.environment_without_home(&[], &[])?;
        let place = ClaudePurgePlace {
            provider_scratch_folder: &sources.provider_scratch_folder,
            spawner: &sources.spawner,
            environment: &environment,
        };
        let purged = purge_claude_conversations(
            &params,
            &place,
            |account| async move { Ok(home_path(&sources.data_folder, &account)) },
            || self.agent_sdk.ready_for_delete(),
        )
        .await;
        drop(hold);
        purged.map_err(internal)
    }

    /// The lead's stored Claude Code conversation, if it has run here.
    pub(super) async fn read_session_leg(
        &self,
        session_id: SessionId,
    ) -> Result<Option<RuntimeBinding>, DriverError> {
        self.sources
            .ports
            .run_engine
            .require_port()
            .map_err(internal)?
            .read_session_leg(session_id, crate::DESCRIPTOR.provider_id())
            .await
            .map_err(DriverError::Internal)
    }
}

impl ClaudeSessionClose {
    // Takes the session's slot for the close, answering the settle cell of a transition that holds
    // it, or of work at rest unless the daemon stops, to wait on and take it again. Once the slot
    // is the close's, a `result` read from then on ends its turn as the daemon's intended close,
    // unless the daemon stops.
    fn take_slot(&mut self, parts: &ClaudeSessionParts) -> Option<ClaudeSlotSettled> {
        match parts.slots().begin_close(self.session_id) {
            ClaudeCloseStart::Empty => None,
            ClaudeCloseStart::Wait(settled) => Some(settled),
            // The daemon's stop ends the work's process with every other, inside its own bound.
            ClaudeCloseStart::Resting(settled) => {
                (self.cause != SessionCloseCause::DaemonStop).then_some(settled)
            }
            ClaudeCloseStart::Closing(slot) => {
                if self.cause != SessionCloseCause::DaemonStop
                    && let Some(stream) = parts.establishment.streams.get(self.session_id)
                {
                    stream.signal_intended_close();
                }
                self.conversation = Some(ended_conversation_of(slot.session()));
                self.slot = Some(slot);
                None
            }
        }
    }
}

// Whether a close for `cause` stops Claude Code's background tasks still running for the session:
// a person's close ends the session, and a move to another provider carries no tool call there as
// work in flight; the conversation itself is kept either way.
fn stops_background_tasks(cause: SessionCloseCause) -> bool {
    match cause {
        SessionCloseCause::Person | SessionCloseCause::ProviderMoved => true,
        SessionCloseCause::UnrecordedOpening | SessionCloseCause::DaemonStop => false,
    }
}

// Forgets what `params`' session held besides its process: a restart waiting for it, its idle
// sleep, its inbox, its controls, with its review finished unless the daemon stops, and its
// reviewer's blocks. The conversation of a process that ended here is read first.
async fn begin_session_close(
    parts: &ClaudeSessionParts,
    params: CloseSessionParams,
) -> ClaudeSessionClose {
    let session_id = params.session_id;
    // Read before the restarts forget it: the conversation of a process that ended here.
    let conversation = parts.restarts.ended_conversation(session_id);
    parts.restarts.forget_session(session_id);
    let task_services = &parts.establishment.task_services;
    task_services.idle_sleep.forget_session(session_id);
    task_services.inboxes.release(session_id);
    parts
        .session_controls
        .forget_session(session_id, params.cause != SessionCloseCause::DaemonStop)
        .await;
    parts.reviewer.forget_session(session_id);
    ClaudeSessionClose {
        session_id,
        cause: params.cause,
        conversation,
        slot: None,
    }
}

// Before the channel closes, tells Claude Code to stop each background task of a tool server still
// running for the closing `session`, the read of what Claude Code kept and the stops ended by
// `deadline`: a session that never resumes would otherwise leave it running with nobody following
// it.
async fn stop_surviving_tasks(
    parts: &ClaudeSessionParts,
    session: &LiveClaudeSession,
    deadline: Instant,
) {
    let session_id = session.session_id;
    let Some(stream) = parts.establishment.streams.get(session_id) else {
        return;
    };
    let stops = async {
        match stream.surviving_held_tasks().await {
            Ok(task_ids) => stop_held_tasks(&*session.channel, task_ids).await,
            Err(error) => tracing::warn!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "what Claude Code keeps of a closing session's background calls could not be \
                 read, so none of its tasks is stopped"
            ),
        }
    };
    if timeout_at(deadline, stops).await.is_err() {
        tracing::warn!(
            %session_id,
            "Claude Code had not answered every stop of a closed session's surviving tasks by \
             the close's deadline, so the stops still waiting are withdrawn"
        );
    }
}
