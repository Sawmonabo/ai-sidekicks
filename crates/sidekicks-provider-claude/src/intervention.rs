//! The Claude driver's interventions on a running turn: a steer is a user message written into the
//! turn with its staged files, which Claude Code reads at its next step, and an interrupt is Claude
//! Code's `interrupt`.
//!
//! A supported interrupt can answer with a refusal, recorded as `Degraded`. A missing control
//! fails the request and leaves the provider responsible for ending the turn. An
//! interrupt past its deadline stops the original process only if the turn still runs alone.
//! A write cut partway stops the process. Any other failure propagates. The run's turn end is held
//! first and a choice Claude Code holds the run on is settled: a refusal is answered `cancelled` in
//! the interrupt's place, its turn end dropped, since the run engine ends the run refused with the
//! interrupt's verdict. Otherwise each helper running in the foreground moves to the background so
//! the interrupt spares it, and the held turn end is delivered `interrupted` once Claude Code
//! answers. An interrupt whose choice takes waiting messages back asks Claude Code to drop the ones
//! it holds and answers their ids, on a build that can; one that cannot answers `Degraded` with the
//! plain interrupt as its fallback.
//!
//! An interrupt on a helper's run holds it at its next tool call and stops its foreground
//! commands. The lead continues.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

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
use crate::delivery::commands::ClaudeTaskOwner;
use crate::delivery::dialogs::ClaudeProviderDialogs;
use crate::delivery::requests::ClaudeInboundRequests;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::pause::ClaudeRunPauses;
use crate::run::controls::{ClaudeChoiceSettling, settle_claude_choice};
use crate::run::routes::{ClaudeChildRunRoute, ClaudeRunRoute};
use crate::run::start::ClaudeRunStart;
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionUnavailableReason, ClaudeUnansweredCause,
};
use crate::session::state::{ClaudeSessionRoutingBand, LiveClaudeSession};
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::{ClaudeControlGuard, ClaudeProcessChannel};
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

/// The turn to interrupt and its pause before any control wait. A carried
/// result can retire the turn while the pause still needs to be cleared.
pub(crate) struct ClaudeLeadInterrupt {
    /// Checks the original turn at the writer.
    pub(crate) current: ClaudeControlGuard,
    pause: Option<Arc<RunId>>,
}

/// Applies interventions to live Claude runs.
pub(crate) struct ClaudeInterventions {
    writer: ClaudeSteerWriter,
    requests: Arc<ClaudeInboundRequests>,
    helper_steers: Arc<Mutex<ClaudeHelperSteers>>,
    message_taken: Arc<PortRegistration<Arc<dyn MessageTakenListener>>>,
    // Each session's steers, in the order handed over: a fair lock, which waiters take in the
    // order they first asked.
    steer_order: Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    // Every session's pauses, which hold a helper an interrupt names.
    pauses: Arc<Mutex<ClaudeRunPauses>>,
}

/// Protects foreground helpers before sending an interrupt to the same turn.
/// A deadline can end the process only while that turn runs alone.
pub(crate) async fn send_claude_interrupt(
    start: &ClaudeRunStart,
    live: &Arc<LiveClaudeSession>,
    cancel_queued: bool,
    current: ClaudeControlGuard,
    answer_by: Option<Instant>,
) -> Result<ClaudeInterruptOutcome, ClaudeSessionError> {
    let answer_by = answer_by.unwrap_or_else(|| Instant::now() + CLAUDE_REQUEST_DEADLINE);
    // Until the interrupt itself is written, any failure to promote a helper
    // leaves the interrupt unsent. A cut pipe has already stopped the process.
    let target = current.clone();
    let timed: ClaudeControlGuard = Arc::new(move || Instant::now() < answer_by && target());
    let guard = match protect_helpers(start, live, timed, answer_by).await {
        Ok(Some(guard)) => guard,
        Ok(None) => return Ok(ClaudeInterruptOutcome::Stopped),
        Err(error @ ClaudeSessionError::Unanswered { .. }) => {
            return Err(ClaudeSessionError::InputUnwritable(std::io::Error::other(
                error,
            )));
        }
        Err(error) => return Err(error),
    };
    match live
        .channel
        .send_control_request_if(
            ClaudeControlRequest::Interrupt { cancel_queued },
            Some(guard),
            Some(answer_by),
        )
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
        }) if can_end_process(start, live, &current) => {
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

// An unanswered request cannot authorize ending a different turn or its helpers.
fn can_end_process(
    start: &ClaudeRunStart,
    live: &LiveClaudeSession,
    current: &ClaudeControlGuard,
) -> bool {
    current()
        && !start
            .streams
            .get(live.session_id)
            .is_some_and(|stream| stream.has_background_work())
        && !start.routes.has_child_run_on(live.session_id)
        && lock(&start.routes.routing_bands)
            .get(&live.session_id)
            .is_none_or(|band| {
                let band = lock(band);
                !band
                    .helper_tasks
                    .keys()
                    .any(|agent| band.router.child_attribution_for(agent).is_some())
            })
}

/// The driver's own interrupt of `run_id`'s turn: the run is marked so the turn end Claude Code
/// then sends is delivered `interrupted`, and unmarked when the interrupt fails, a refusal
/// included, since returning would claim an interrupt that did not happen.
pub(crate) async fn interrupt_claude_turn(
    start: &ClaudeRunStart,
    live: &Arc<LiveClaudeSession>,
    run_id: RunId,
    current: ClaudeControlGuard,
) -> Result<(), ClaudeSessionError> {
    if !current() {
        return Err(no_live_run(run_id));
    }
    let stream = start.streams.get(live.session_id);
    let hook = live.interrupt_hooks.capture(start, live, Some(run_id));
    if let Some(stream) = &stream {
        stream.mark_interrupted(run_id);
    }
    let is_running = stream
        .as_ref()
        .is_some_and(|stream| stream.has_open_turn(run_id));
    let sent = send_claude_interrupt(start, live, false, current, None).await;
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
        lock(&self.writer.start.routes.routing_bands).insert(session_id, band);
    }

    /// The tool call a thread of `session_id` waits on for the helper `subagent_id`, while one
    /// waits on it in the foreground.
    pub(crate) fn awaited_helper_call(
        &self,
        session_id: SessionId,
        subagent_id: &str,
    ) -> Option<String> {
        let band = lock(&self.writer.start.routes.routing_bands)
            .get(&session_id)
            .cloned()?;
        lock(&band)
            .router
            .call_awaiting_child(subagent_id)
            .map(str::to_owned)
    }

    /// Forgets a session whose process is gone: its held steers are dropped unwritten, the queue
    /// handing them again, and its helpers' tracking goes.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.writer.held).take_all(session_id);
        lock(&self.writer.start.routes.routing_bands).remove(&session_id);
        lock(&self.helper_steers).forget_session(session_id);
        lock(&self.steer_order).remove(&session_id);
    }

    /// A reported lead pause has already ended its turn. Settle that run
    /// locally under the pause lock, or return the active turn to interrupt.
    pub(crate) fn prepare_lead_interrupt(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
    ) -> Result<Option<ClaudeLeadInterrupt>, ClaudeSessionError> {
        let start = &self.writer.start;
        let session = live.session_id;
        let mut pauses = lock(&self.pauses);
        if let Some(current) = start.lead_control(live, Some(run_id)) {
            let pause = pauses
                .lead_pause(&session)
                .cloned()
                .filter(|owner| **owner == run_id);
            return Ok(Some(ClaudeLeadInterrupt { current, pause }));
        }
        if pauses.reported_lead_pause(&session) == Some(&run_id)
            && start.is_live(live)
            && start
                .streams
                .get(session)
                .is_some_and(|stream| stream.interrupt_paused_lead(&start.routes, run_id))
        {
            pauses.resume_lead(&session);
            return Ok(None);
        }
        Err(no_live_run(run_id))
    }

    /// An interrupt can win before the pause takes effect. Retire only the
    /// original run's pause, even when the result beat the control reply.
    pub(crate) fn clear_interrupted_pause(&self, session: SessionId, target: &ClaudeLeadInterrupt) {
        let Some(original) = &target.pause else {
            return;
        };
        let mut pauses = lock(&self.pauses);
        if pauses
            .lead_pause(&session)
            .is_some_and(|current| Arc::ptr_eq(current, original))
        {
            pauses.resume_lead(&session);
        }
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
        let takes_messages_back =
            payload.reorders_waiting || payload.pending != InterruptPendingChoice::NextTurn;
        let Some(target) = self.prepare_lead_interrupt(&live, run_id)? else {
            return Ok(self
                .finish_held(&live, run_id, takes_messages_back, false, applied())
                .await);
        };
        // Held before a refusal's cancel goes, so the turn end Claude Code sends once it reads the
        // cancel is never delivered as the run's end.
        if let Some(stream) = &stream {
            stream.hold_turn_end_for_interrupt(run_id);
        }
        let can_cancel_queued = self.declares_cancel_queued(&live);
        // Every request the Stop sends, a write that stalls included, goes within the answer's
        // deadline. A refusal's cancel can settle the run before the interrupt.
        let is_running = stream
            .as_ref()
            .is_some_and(|stream| stream.has_open_turn(run_id));
        let hook = live
            .interrupt_hooks
            .capture(&self.writer.start, &live, Some(run_id));
        let settled = timeout_at(
            answer_by,
            settle_claude_choice(
                &self.writer.dialogs,
                &live,
                run_id,
                ClaudeChoiceSettling::PersonInterrupt,
            ),
        )
        .await;
        let outcome = match settled {
            Ok(Ok(false)) => {
                send_claude_interrupt(
                    &self.writer.start,
                    &live,
                    takes_messages_back && can_cancel_queued,
                    target.current.clone(),
                    Some(answer_by),
                )
                .await
            }
            Ok(Ok(true)) => {
                self.clear_interrupted_pause(session_id, &target);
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
            Err(_) if can_end_process(&self.writer.start, &live, &target.current) => {
                live.channel.terminate().await;
                Ok(ClaudeInterruptOutcome::Stopped)
            }
            Err(elapsed) => {
                if let Some(stream) = &stream {
                    stream.release_daemon_end(run_id);
                }
                return Err(DriverError::Internal(Box::new(elapsed)));
            }
        };
        let outcome = match outcome {
            Ok(outcome) => Some(outcome),
            Err(
                error @ ClaudeSessionError::ControlRequestRefused {
                    subtype: ClaudeControlSubtype::Interrupt,
                    ..
                },
            ) if error.unsupported_control().is_none() => None,
            Err(error) => {
                if let Some(stream) = &stream {
                    stream.release_daemon_end(run_id);
                }
                return Err(error.into());
            }
        };
        self.clear_interrupted_pause(session_id, &target);
        if let Some(stream) = &stream {
            stream.interrupt_daemon_end(run_id).await;
            // The turn Claude Code answered with still open ends first by its own `result`,
            // so that end, a turn too long for the window cut and failed included, is the
            // run's one end, which the run engine's end of the interrupt then finds.
            if matches!(outcome, Some(ClaudeInterruptOutcome::Answered(_)))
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
        }
        let is_stopped = matches!(outcome, Some(ClaudeInterruptOutcome::Stopped));
        if is_running
            && outcome.is_some()
            && let Some(hook) = hook
        {
            hook.notify(is_stopped);
        }
        let response = match outcome {
            Some(ClaudeInterruptOutcome::Answered(receipt)) => {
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
            Some(ClaudeInterruptOutcome::Stopped) => applied(),
            None => ApplyInterventionResponse {
                status: InterventionResultStatus::Degraded,
                ..applied()
            },
        };
        Ok(self
            .finish_held(&live, run_id, takes_messages_back, is_stopped, response)
            .await)
    }

    async fn finish_held(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        takes_messages_back: bool,
        is_stopped: bool,
        mut response: ApplyInterventionResponse,
    ) -> ApplyInterventionResponse {
        // The rows held behind a `Send now`: taken back with the waiting messages, or written
        // after the interrupt, in order and with no mark, so they open the next turn; a stopped
        // process drops them unwritten, and the queue hands them again.
        let held = lock(&self.writer.held).take_run(live.session_id, run_id);
        if takes_messages_back {
            response
                .canceled
                .extend(held.into_iter().map(|row| row.dispatch.item_id));
        } else if !is_stopped {
            self.writer.write_released(live, held, false).await;
        }
        response
    }

    /// Interrupts a helper's run alone: the helper is held at its next tool call, as a pause holds
    /// it, and its foreground commands are stopped together. A missing stop control proves
    /// nothing about a command's end. A stopped process ends every command.
    pub(crate) async fn interrupt_helper(
        &self,
        run_id: RunId,
        route: &ClaudeChildRunRoute,
    ) -> Result<ApplyInterventionResponse, DriverError> {
        let live = self.writer.start.live_session(route.session_id)?;
        let owns_helper = self
            .writer
            .start
            .helper_control(&live, run_id, route)
            .ok_or_else(|| no_live_run(run_id))?;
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
        let report = {
            let mut pauses = lock(&self.pauses);
            if !owns_helper()
                || pauses
                    .helper_stop_reason(&route.session_id, route.agent_id.as_str())
                    .is_some()
            {
                return Err(no_live_run(run_id).into());
            }
            pauses.hold_interrupted_helper(&route.session_id, route.agent_id.as_str())
        };
        let stream = self.writer.start.streams.get(route.session_id);
        let ids = stream
            .as_ref()
            .map_or_default(|stream| stream.command_ids_of_run(run_id));
        let stops = ids.into_iter().filter_map(|task_id| {
            let stream = stream.as_ref()?.clone();
            let original = stream.held_command(&task_id)?;
            let ClaudeTaskOwner::Helper(account, invocation) = &original.owner else {
                return None;
            };
            let (_, current_account) = live.account.admission()?;
            if original.start.run_id != run_id
                || original.start.binding_id != route.binding_id
                || original.start.is_backgrounded
                || !current_account.ptr_eq(account)
                || !invocation.ptr_eq(&Arc::downgrade(&route.backgrounded))
            {
                return None;
            }
            let owns_helper = owns_helper.clone();
            let id = task_id.clone();
            let current: ClaudeControlGuard = Arc::new(move || {
                owns_helper()
                    && stream.held_command(&id).is_some_and(|held| {
                        original.same_task(&held) && !held.start.is_backgrounded
                    })
            });
            Some(stop_helper_command(&live, task_id, current))
        });
        let stopped = futures::future::join_all(stops).await;
        let is_closing = stopped
            .iter()
            .any(|stop| matches!(stop, Ok(HelperCommandStop::ProcessStopped)));
        let mut failed = false;
        if !is_closing {
            for stop in stopped {
                failed |= stop? == HelperCommandStop::Failed;
            }
        }
        if !failed {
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

// A stop naming a task by id alone must still belong to the original command.
async fn stop_helper_command(
    live: &LiveClaudeSession,
    task_id: String,
    current: ClaudeControlGuard,
) -> Result<HelperCommandStop, ClaudeSessionError> {
    let stopped = live
        .channel
        .send_control_request_if(
            ClaudeControlRequest::StopTask {
                task_id: task_id.clone(),
            },
            Some(current.clone()),
            None,
        )
        .await;
    Ok(match stopped {
        Err(error) if error.unsupported_control() == Some(ClaudeControlSubtype::StopTask) => {
            return Err(error);
        }
        Ok(_) => HelperCommandStop::Ended,
        Err(
            ClaudeSessionError::ControlRequestRefused { .. }
            | ClaudeSessionError::InputUnwritable(_),
        ) if !current() => HelperCommandStop::Ended,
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
    })
}

// A native foreground wait can precede delivery of the helper's child route.
fn waiting_helper<'a>(
    band: &'a ClaudeSessionRoutingBand,
    call: &str,
) -> Option<&'a Arc<OnceLock<()>>> {
    let agent = band.router.child_waiting_on_call(call)?;
    Some(&band.active_helper(agent)?.backgrounded)
}

// Only move the calls the lead waits on. A bare request would also move
// commands. Check every remaining wait again when the interrupt reaches stdin.
async fn protect_helpers(
    start: &ClaudeRunStart,
    live: &Arc<LiveClaudeSession>,
    current: ClaudeControlGuard,
    answer_by: Instant,
) -> Result<Option<ClaudeControlGuard>, ClaudeSessionError> {
    let Some(band) = lock(&start.routes.routing_bands)
        .get(&live.session_id)
        .cloned()
    else {
        return Ok(Some(current));
    };
    let parent = live.provider_session_id.clone();
    let calls = {
        let band = lock(&band);
        band.router
            .calls_awaited_by(&parent)
            .into_iter()
            .filter_map(|call| {
                let invocation = waiting_helper(&band, &call)?.clone();
                Some((call, invocation))
            })
            .collect::<Vec<_>>()
    };
    let moves = calls.into_iter().map(|(call, invocation)| {
        let band = Arc::clone(&band);
        let current = current.clone();
        let expected = invocation.clone();
        let id = call.clone();
        let guard: ClaudeControlGuard = Arc::new(move || {
            current()
                && waiting_helper(&lock(&band), &id)
                    .is_some_and(|target| Arc::ptr_eq(target, &expected))
        });
        async move {
            let moved =
                request_claude_background_task(&*live.channel, &call, Some(guard), Some(answer_by))
                    .await;
            (call, invocation, moved)
        }
    });
    let moves = futures::future::join_all(moves).await;
    if moves
        .iter()
        .any(|(_, _, result)| result.as_ref().is_err_and(is_cut_write))
    {
        return Ok(None);
    }
    let mut confirmed = HashMap::new();
    for (call, invocation, moved) in moves {
        if !waiting_helper(&lock(&band), &call)
            .is_some_and(|target| Arc::ptr_eq(target, &invocation))
        {
            continue;
        }
        if invocation.get().is_none() && !moved? {
            return Err(ClaudeSessionError::InputUnwritable(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Claude Code is still waiting for a foreground helper",
            )));
        }
        confirmed.insert(call, invocation);
    }
    Ok(Some(Arc::new(move || {
        if !current() {
            return false;
        }
        let band = lock(&band);
        band.router
            .calls_awaited_by(&parent)
            .into_iter()
            .all(|call| {
                waiting_helper(&band, &call)
                    .zip(confirmed.get(&call))
                    .is_some_and(|(waiting, moved)| Arc::ptr_eq(waiting, moved))
            })
    })))
}

/// Claude Code defaults the flag inside a successful response object to true.
/// A missing object is unresolved. A cut write stops the process.
pub(crate) async fn request_claude_background_task(
    channel: &dyn ClaudeProcessChannel,
    tool_use_id: &str,
    current: Option<ClaudeControlGuard>,
    answer_by: Option<Instant>,
) -> Result<bool, ClaudeSessionError> {
    let answer = channel
        .send_control_request_if(
            ClaudeControlRequest::BackgroundTasks {
                tool_use_id: Some(tool_use_id.to_owned()),
            },
            current,
            answer_by,
        )
        .await;
    if let Err(error) = &answer {
        stop_on_cut_write(channel, error).await;
    }
    answer?
        .response
        .and_then(|response| read_object::<ClaudeBackgroundTasksReply>(response.get()))
        .map(|reply| reply.backgrounded.unwrap_or(true))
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

/// The requested run has no current control target.
pub(crate) fn no_live_run(run_id: RunId) -> ClaudeSessionError {
    ClaudeSessionError::Unavailable {
        reason: ClaudeSessionUnavailableReason::NoLiveRun,
        detail: None,
        session_id: None,
        run_id: Some(run_id),
    }
}

#[cfg(test)]
mod tests;
