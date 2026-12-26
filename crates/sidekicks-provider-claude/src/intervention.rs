//! The Claude driver's interventions on a running turn: a steer is a user message written into the
//! turn with its staged files, which Claude Code reads at its next step, and an interrupt is Claude
//! Code's `interrupt`.
//!
//! A typed refusal of the interrupt means Claude Code answered: `Degraded`, with no fallback. An
//! interrupt left unanswered past its deadline, or whose write was cut partway, stops the process
//! instead, which ends the turn as surely. Any other failure propagates. The run's turn end is held
//! first and a choice Claude Code holds the run on is settled: a refusal is answered `cancelled` in
//! the interrupt's place, its turn end dropped, since the run engine ends the run refused with the
//! interrupt's verdict. Otherwise each helper running in the foreground moves to the background so
//! the interrupt spares it, and the held turn end is delivered `interrupted` once Claude Code
//! answers. An interrupt whose choice takes waiting messages back asks Claude Code to drop the ones
//! it holds and answers their ids, on a build that can; one that cannot answers `Degraded` with the
//! plain interrupt as its fallback.
//!
//! An interrupt on a helper's run holds that helper at its next tool call and stops the commands it
//! runs, its lead going on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::MessageTakenListener;
use sidekicks_provider::driver::run_control::{
    ApplyInterventionParams, ApplyInterventionResponse, InterruptPayload, InterruptPendingChoice,
    InterventionResultStatus,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::time::{Instant, timeout_at};

use self::held_steers::ClaudeHeldSteers;
use crate::delivery::dialogs::ClaudeProviderDialogs;
use crate::delivery::requests::ClaudeInboundRequests;
use crate::delivery::stream::ClaudeSessionStream;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::interrupt::ClaudeInterrupt;
use crate::hooks::pause::ClaudeRunPauses;
use crate::run::controls::{ClaudeChoiceSettling, settle_claude_choice};
use crate::run::routes::{ClaudeChildRunRoute, ClaudeRunRoute};
use crate::run::start::ClaudeRunStart;
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionUnavailableReason, ClaudeUnansweredCause,
};
use crate::session::state::{ClaudeSessionRoutingBand, ClaudeToolCallThread, LiveClaudeSession};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{
    ClaudeBackgroundTasksReply, ClaudeControlRequest, ClaudeControlSubtype, ClaudeInterruptReceipt,
};
use crate::session::transport::inbound::read_object;

mod held_steers;
mod steers;

// The capability a build declares when its interrupt can drop the messages it holds and list them.
const CLAUDE_INTERRUPT_CANCEL_QUEUED_CAPABILITY: &str = "interrupt_cancel_queued_v1";

// The fallback a build without that capability takes: a plain interrupt.
const CLAUDE_PLAIN_INTERRUPT_FALLBACK: &str = "plain-interrupt";

/// How Claude Code settled an interrupt: answered, or stopped because it gave no answer in time.
#[derive(Debug)]
pub(crate) enum ClaudeInterruptOutcome {
    /// Claude Code answered, with its receipt.
    Answered(ClaudeInterruptReceipt),
    /// The process was stopped, which ends its turn as surely.
    Stopped,
}

#[derive(PartialEq)]
enum HelperCommandStop {
    Ended,
    ProcessStopped,
    Failed,
}

// What a steer's write reaches, shared with the task that writes the rows a `Send now` held.
#[derive(Clone)]
struct ClaudeSteerWriter {
    start: ClaudeRunStart,
    dialogs: Arc<ClaudeProviderDialogs<ClaudeStreamDialogPorts>>,
    held: Arc<Mutex<ClaudeHeldSteers>>,
}

/// Applies interventions to live Claude runs.
pub(crate) struct ClaudeInterventions {
    writer: ClaudeSteerWriter,
    requests: Arc<ClaudeInboundRequests>,
    helper_steers: Arc<Mutex<ClaudeHelperSteers>>,
    message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
    // Each live session's routing band, whose router knows the calls the session's thread waits
    // on, its foreground helpers, and whose accountant the usage the thread was last metered at.
    routing_bands: Mutex<HashMap<SessionId, Arc<Mutex<ClaudeSessionRoutingBand>>>>,
    // Each session's steers, in the order handed over: a fair lock, which waiters take in the
    // order they first asked.
    steer_order: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    // Every session's pauses, which hold a helper an interrupt names.
    pauses: Arc<Mutex<ClaudeRunPauses>>,
}

/// Sends `interrupt`; a process that does not answer within the request deadline, or whose input
/// took only part of the request's line, is stopped, and its exit takes the restart path. Fails as
/// the request fails otherwise, a refusal included.
pub(crate) async fn send_claude_interrupt(
    live: &LiveClaudeSession,
    cancel_queued: bool,
) -> Result<ClaudeInterruptOutcome, ClaudeSessionError> {
    match live
        .channel
        .send_control_request(ClaudeControlRequest::Interrupt { cancel_queued })
        .await
    {
        Ok(answer) => Ok(ClaudeInterruptOutcome::Answered(
            answer
                .response
                .and_then(|response| serde_json::from_str(response.get()).ok())
                .unwrap_or_default(),
        )),
        Err(ClaudeSessionError::Unanswered {
            cause: ClaudeUnansweredCause::Deadline,
            ..
        }) => {
            live.channel.terminate().await;
            Ok(ClaudeInterruptOutcome::Stopped)
        }
        Err(error) if stop_on_cut_write(&*live.channel, &error).await => {
            Ok(ClaudeInterruptOutcome::Stopped)
        }
        Err(error) => Err(error),
    }
}

/// Stops the process on `channel` when `error` is a request cut mid-write, which leaves its input
/// mid-frame; answers whether it did.
pub(crate) async fn stop_on_cut_write(
    channel: &dyn ClaudeProcessChannel,
    error: &ClaudeSessionError,
) -> bool {
    let is_cut = is_cut_write(error);
    if is_cut {
        channel.terminate().await;
    }
    is_cut
}

/// The driver's own interrupt of `run_id`'s turn: the run is marked so the turn end Claude Code
/// then sends is delivered `interrupted`, and unmarked when the interrupt fails, a refusal
/// included, since returning would claim an interrupt that did not happen.
pub(crate) async fn interrupt_claude_turn(
    live: &LiveClaudeSession,
    stream: Option<&ClaudeSessionStream>,
    run_id: RunId,
    hook: Option<ClaudeInterrupt>,
) -> Result<(), ClaudeSessionError> {
    if let Some(stream) = stream {
        stream.mark_interrupted(run_id);
    }
    let is_running = stream.is_some_and(|stream| stream.has_open_turn(run_id));
    let sent = send_claude_interrupt(live, false).await;
    if is_running && let (Ok(outcome), Some(hook)) = (&sent, hook) {
        hook.notify(matches!(outcome, ClaudeInterruptOutcome::Stopped));
    }
    if let (Err(_), Some(stream)) = (&sent, stream) {
        stream.unmark_interrupted(run_id);
    }
    sent.map(drop)
}

impl ClaudeInterventions {
    /// Interventions starting next turns through `start`, settling choices through `dialogs`,
    /// holding a `Send now` while `requests` holds an ask open, reaching helpers through
    /// `helper_steers`, which the session's hooks fill, and holding an interrupted helper through
    /// `pauses`.
    pub(crate) fn new(
        start: ClaudeRunStart,
        dialogs: Arc<ClaudeProviderDialogs<ClaudeStreamDialogPorts>>,
        requests: Arc<ClaudeInboundRequests>,
        helper_steers: Arc<Mutex<ClaudeHelperSteers>>,
        pauses: Arc<Mutex<ClaudeRunPauses>>,
        message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
    ) -> Self {
        Self {
            writer: ClaudeSteerWriter {
                start,
                dialogs,
                held: Arc::new(Mutex::new(ClaudeHeldSteers::default())),
            },
            requests,
            helper_steers,
            message_taken,
            routing_bands: Mutex::new(HashMap::new()),
            steer_order: Mutex::new(HashMap::new()),
            pauses,
        }
    }

    /// Writes a steer into its run's turn, or carries out an interrupt. Steers on one session are
    /// written in the order they were handed over, however long their files take to read. Fails
    /// `NoLiveRun` when the run has no live process, with `SteerTurnEnded` when the run's turn
    /// ended before its steer could go, as the files' read fails before anything is sent,
    /// `session.message.resetRefused` with nothing written for a lead's steer that would reset the
    /// session, and as a write or the interrupt fails; nothing is written twice.
    pub(crate) async fn apply_intervention(
        &self,
        params: ApplyInterventionParams,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        match params {
            ApplyInterventionParams::Steer {
                target_run_id,
                client_idempotency_key,
                payload,
                ..
            } => {
                self.steer(target_run_id, client_idempotency_key, payload)
                    .await
            }
            ApplyInterventionParams::Interrupt {
                target_run_id,
                payload,
                ..
            } => self.interrupt(target_run_id, &payload).await,
        }
    }

    /// Withdraws a steer held behind a `Send now`, which never reached Claude Code; answers
    /// whether it was held.
    pub(crate) fn withdraw_held(&self, session_id: SessionId, message_id: &QueueItemId) -> bool {
        lock(&self.writer.held).withdraw(session_id, message_id)
    }

    /// Reaches the foreground helpers of `session_id`'s adopted process through its routing
    /// `band`, until the session is forgotten.
    pub(crate) fn register_routing_band(
        &self,
        session_id: SessionId,
        band: Arc<Mutex<ClaudeSessionRoutingBand>>,
    ) {
        lock(&self.routing_bands).insert(session_id, band);
    }

    /// The tool call a thread of `session_id` waits on for the helper `subagent_id`, while one
    /// waits on it in the foreground.
    pub(crate) fn awaited_helper_call(
        &self,
        session_id: SessionId,
        subagent_id: &str,
    ) -> Option<String> {
        let band = lock(&self.routing_bands).get(&session_id).cloned()?;
        lock(&band)
            .router
            .call_awaiting_child(subagent_id)
            .map(str::to_owned)
    }

    /// The thread of `session_id`'s stream that made the MCP tool call `call_id`; `None` when
    /// the stream made no such call, or answered it already.
    pub(crate) fn mcp_tool_call_thread(
        &self,
        session_id: SessionId,
        call_id: &str,
    ) -> Option<ClaudeToolCallThread> {
        let band = lock(&self.routing_bands).get(&session_id).cloned()?;
        lock(&band).mcp_tool_calls.get(call_id).cloned()
    }

    /// Forgets a session whose process is gone: its held steers are dropped unwritten, the queue
    /// handing them again, and its helpers' tracking goes.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.writer.held).take_all(session_id);
        lock(&self.routing_bands).remove(&session_id);
        lock(&self.helper_steers).forget_session(session_id);
        lock(&self.steer_order).remove(&session_id);
    }

    async fn interrupt(
        &self,
        run_id: RunId,
        payload: &InterruptPayload,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        // The Stop answers within one request deadline of the press, however many requests the
        // choice's settle, the helpers' moves, the interrupt and a cut of a turn too long for the
        // window send: every request and wait below takes what is left of it. The cut goes on past
        // the answer and its failure stays the run's end unless another lands first, whose
        // refused turn the queue then cuts and hands back.
        let answer_by = Instant::now() + CLAUDE_REQUEST_DEADLINE;
        let routes = &self.writer.start.routes;
        // A run apart from the session's process stops its own process, whose end the daemon
        // writes.
        if routes.stop_apart_run(run_id, true) {
            return Ok(applied());
        }
        let route = routes.route_of(run_id);
        if let Some(ClaudeRunRoute::Child(child)) = &route {
            return self.interrupt_helper(run_id, child).await;
        }
        let live = self.writer.start.live_session_for_run(run_id)?;
        let session_id = live.session_id;
        let stream = self.writer.start.streams.get(session_id);
        // A run whose turn did not fit the window ends failed as the cut of that turn answers, a
        // cut that stops any turn Claude Code runs meanwhile, so nothing is sent and the stop
        // answers once that end is written, which the run engine's own end then finds, or at the
        // answer's deadline.
        if let Some(stream) = &stream
            && stream.is_end_held_for_cut(run_id)
        {
            drop(timeout_at(answer_by, stream.when_too_long_run_ended(run_id)).await);
            return Ok(applied());
        }
        // Held before a refusal's cancel goes, so the turn end Claude Code sends once it reads the
        // cancel is never delivered as the run's end.
        if let Some(stream) = &stream {
            stream.hold_turn_end_for_interrupt(run_id);
        }
        let takes_messages_back =
            payload.reorders_waiting || payload.pending != InterruptPendingChoice::NextTurn;
        let can_cancel_queued = self.declares_cancel_queued(&live);
        // Every request the Stop sends, a write that stalls included, goes within the answer's
        // deadline; `None` where a refusal's cancel settled the run instead.
        let is_running = stream
            .as_ref()
            .is_some_and(|stream| stream.has_open_turn(run_id));
        let hook = live
            .interrupt_hooks
            .capture(&self.writer.start, &live, Some(run_id));
        let sent = timeout_at(answer_by, async {
            if settle_claude_choice(
                &self.writer.dialogs,
                &live,
                run_id,
                ClaudeChoiceSettling::PersonInterrupt,
            )
            .await?
            {
                return Ok(None);
            }
            // A process stopped while its helpers moved ends its turn as surely as the interrupt.
            if self.background_foreground_helpers(&live).await {
                return Ok(Some(Ok(ClaudeInterruptOutcome::Stopped)));
            }
            Ok::<_, DriverError>(Some(
                send_claude_interrupt(&live, takes_messages_back && can_cancel_queued).await,
            ))
        })
        .await;
        let outcome = match sent {
            Ok(Ok(Some(outcome))) => outcome,
            Ok(Ok(None)) => {
                // The run engine writes the run's end with this interrupt's verdict.
                if let Some(stream) = &stream {
                    stream.confirm_daemon_end(run_id);
                }
                return Ok(applied());
            }
            Ok(Err(error)) => {
                if let Some(stream) = &stream {
                    stream.release_daemon_end(run_id);
                }
                return Err(error);
            }
            // Past the deadline the process is stopped, which ends the turn as surely as the
            // interrupt it did not answer.
            Err(_elapsed) => {
                live.channel.terminate().await;
                Ok(ClaudeInterruptOutcome::Stopped)
            }
        };
        let is_answered = match &outcome {
            Ok(_) | Err(ClaudeSessionError::ControlRequestRefused { .. }) => true,
            Err(_) => false,
        };
        if let Some(stream) = &stream {
            if is_answered {
                stream.interrupt_daemon_end(run_id).await;
                // The turn Claude Code answered with still open ends first by its own `result`,
                // so that end, a turn too long for the window cut and failed included, is the
                // run's one end, which the run engine's end of the interrupt then finds.
                if matches!(outcome, Ok(ClaudeInterruptOutcome::Answered(_)))
                    && !stream.is_end_held_for_cut(run_id)
                {
                    stream
                        .when_open_turn_ended(
                            run_id,
                            answer_by.saturating_duration_since(Instant::now()),
                        )
                        .await;
                }
                // A turn too long for the window is cut instead, its failure the run's one end.
                drop(timeout_at(answer_by, stream.when_too_long_run_ended(run_id)).await);
            } else {
                stream.release_daemon_end(run_id);
            }
        }
        let is_stopped = matches!(outcome, Ok(ClaudeInterruptOutcome::Stopped));
        if is_running
            && outcome.is_ok()
            && let Some(hook) = hook
        {
            hook.notify(is_stopped);
        }
        let mut response = match outcome {
            Ok(ClaudeInterruptOutcome::Answered(receipt)) => {
                let mut response = applied();
                response.canceled = self.take_canceled(session_id, receipt);
                if takes_messages_back && !can_cancel_queued {
                    response.status = InterventionResultStatus::Degraded;
                    response.fallback_action = Some(
                        FreeFormText::new(CLAUDE_PLAIN_INTERRUPT_FALLBACK.to_owned())
                            .expect("the plain interrupt's name fits a fallback"),
                    );
                }
                response
            }
            Ok(ClaudeInterruptOutcome::Stopped) => applied(),
            Err(ClaudeSessionError::ControlRequestRefused { .. }) => ApplyInterventionResponse {
                status: InterventionResultStatus::Degraded,
                ..applied()
            },
            Err(error) => return Err(error.into()),
        };
        // The rows held behind a `Send now`: taken back with the waiting messages, or written
        // after the interrupt, in order and with no mark, so they open the next turn; a stopped
        // process drops them unwritten, and the queue hands them again.
        let held = lock(&self.writer.held).take_all(session_id);
        if takes_messages_back {
            response
                .canceled
                .extend(held.into_iter().map(|row| row.dispatch.item_id));
        } else if !is_stopped {
            self.writer.write_released(&live, held, false).await;
        }
        Ok(response)
    }

    // Interrupts a helper's run alone: the helper is held at its next tool call, as a pause holds
    // it, and each command it runs is stopped, all at once; the lead's turn goes on. Claude Code's
    // refusal of a stop names a task it no longer holds, so that command no longer runs, and a stop
    // whose write was cut stops the process, whose end ends its commands; any other failed stop
    // answers `Degraded`, since not every command could be stopped.
    async fn interrupt_helper(
        &self,
        run_id: RunId,
        route: &ClaudeChildRunRoute,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let live = self.writer.start.live_session(route.session_id)?;
        let hook = live
            .interrupt_hooks
            .capture(&self.writer.start, &live, Some(run_id));
        if settle_claude_choice(
            &self.writer.dialogs,
            &live,
            run_id,
            ClaudeChoiceSettling::Interrupt,
        )
        .await?
        {
            return Ok(applied());
        }
        let report =
            lock(&self.pauses).hold_interrupted_helper(&route.session_id, route.agent_id.as_str());
        let command_ids = self
            .writer
            .start
            .streams
            .get(route.session_id)
            .map_or_else(Vec::new, |stream| stream.command_ids_of_run(run_id));
        let stops = command_ids.into_iter().map(|task_id| {
            let live = &live;
            async move {
                let stopped = live
                    .channel
                    .send_control_request(ClaudeControlRequest::StopTask {
                        task_id: task_id.clone(),
                    })
                    .await;
                match stopped {
                    Ok(_) | Err(ClaudeSessionError::ControlRequestRefused { .. }) => {
                        HelperCommandStop::Ended
                    }
                    Err(error) if stop_on_cut_write(&*live.channel, &error).await => {
                        HelperCommandStop::ProcessStopped
                    }
                    Err(error) => {
                        tracing::warn!(
                            session_id = %live.session_id,
                            task_id,
                            error = &error as &(dyn std::error::Error + 'static),
                            "a command of an interrupted Claude Code helper could not be stopped"
                        );
                        HelperCommandStop::Failed
                    }
                }
            }
        });
        let stopped = futures::future::join_all(stops).await;
        let is_closing = stopped.contains(&HelperCommandStop::ProcessStopped);
        if is_closing || !stopped.contains(&HelperCommandStop::Failed) {
            if let Some(hook) = hook
                && report.set(()).is_ok()
            {
                hook.notify(is_closing);
            }
            return Ok(applied());
        }
        Ok(ApplyInterventionResponse {
            status: InterventionResultStatus::Degraded,
            ..applied()
        })
    }

    // Moves each helper the session's own thread waits on to the background, one request per
    // helper, all sent at once so the interrupt waits one request deadline at most; never the bare
    // request, which would move a running command too, which the interrupt is meant to end. A
    // helper's helper stays, since its helper waits on it, not the session. A refusal is recorded
    // and the interrupt still goes; answers whether a cut write stopped the process.
    async fn background_foreground_helpers(&self, live: &LiveClaudeSession) -> bool {
        let band = lock(&self.routing_bands).get(&live.session_id).cloned();
        let tool_use_ids = band.map_or_else(Vec::new, |band| {
            lock(&band)
                .router
                .calls_awaited_by(&live.provider_session_id)
        });
        let moves = tool_use_ids.into_iter().map(|tool_use_id| async move {
            let moved = request_claude_background_task(&*live.channel, &tool_use_id).await;
            if let Err(error) = &moved {
                tracing::warn!(
                    session_id = %live.session_id,
                    tool_use_id,
                    error = error as &(dyn std::error::Error + 'static),
                    "a Claude Code helper could not move to the background before an interrupt"
                );
            }
            moved
        });
        futures::future::join_all(moves)
            .await
            .iter()
            .any(|moved| moved.as_ref().is_err_and(is_cut_write))
    }

    fn declares_cancel_queued(&self, live: &LiveClaudeSession) -> bool {
        self.writer
            .start
            .handshakes
            .held_handshake_for(live.session_id, &live.provider_session_id)
            .is_some_and(|held| {
                held.declaration
                    .capabilities
                    .iter()
                    .any(|capability| capability == CLAUDE_INTERRUPT_CANCEL_QUEUED_CAPABILITY)
            })
    }

    // The receipt's dropped messages that read as queue items, each settled with no report, and
    // a run carried over for one of them let go.
    fn take_canceled(
        &self,
        session_id: SessionId,
        receipt: ClaudeInterruptReceipt,
    ) -> Vec<QueueItemId> {
        let mut carried_runs = Vec::new();
        let mut rollbacks = Vec::new();
        let canceled = {
            let mut prompts = lock(&self.writer.start.prompts);
            receipt
                .cancelled
                .map_or_default(|canceled| canceled.0)
                .into_iter()
                .filter_map(|uuid| {
                    let (run, rollback) = prompts.drop_input(session_id, &uuid);
                    carried_runs.extend(run);
                    rollbacks.extend(rollback);
                    prompts.take_canceled(session_id, &uuid)
                })
                .collect()
        };
        for rollback in rollbacks {
            rollback();
        }
        if let Some(stream) = self.writer.start.streams.get(session_id) {
            for run_id in carried_runs {
                stream.release_carried_turn(run_id);
            }
        }
        canceled
    }
}

/// Ask the process running this call to move it to the background. Only a boolean receipt
/// confirms the outcome. A cut write stops this process before another request can follow.
pub(crate) async fn request_claude_background_task(
    channel: &dyn ClaudeProcessChannel,
    tool_use_id: &str,
) -> Result<bool, ClaudeSessionError> {
    let answer = channel
        .send_control_request(ClaudeControlRequest::BackgroundTasks {
            tool_use_id: Some(tool_use_id.to_owned()),
        })
        .await;
    if let Err(error) = &answer {
        stop_on_cut_write(channel, error).await;
    }
    answer?
        .response
        .and_then(|response| read_object::<ClaudeBackgroundTasksReply>(response.get()))
        .and_then(|reply| reply.backgrounded)
        .ok_or(ClaudeSessionError::Unanswered {
            subtype: ClaudeControlSubtype::BackgroundTasks,
            cause: ClaudeUnansweredCause::MalformedReply,
        })
}

// Whether `error` is a request cut mid-write, which leaves the process's input mid-frame, so no
// later write would read whole.
fn is_cut_write(error: &ClaudeSessionError) -> bool {
    matches!(
        error,
        ClaudeSessionError::Unanswered {
            cause: ClaudeUnansweredCause::WriteCut,
            ..
        }
    )
}

fn applied() -> ApplyInterventionResponse {
    ApplyInterventionResponse {
        status: InterventionResultStatus::Applied,
        fallback_action: None,
        canceled: Vec::new(),
    }
}

fn no_live_run(run_id: RunId) -> ClaudeSessionError {
    ClaudeSessionError::Unavailable {
        reason: ClaudeSessionUnavailableReason::NoLiveRun,
        detail: None,
        session_id: None,
        run_id: Some(run_id),
    }
}

#[cfg(test)]
mod tests;
