//! The controls on a live Claude run: its interrupt, pause and continue by the daemon's own hooks,
//! taking back a message Claude Code has not read yet, answering a request or a choice Claude Code
//! holds the run on, moving a running command or helper to the background, and the person's
//! `Allow once` on a block by Claude Code's reviewer. A choice is settled before an interrupt or a
//! message goes, as Claude Code itself would settle it.

use std::sync::{Arc, Mutex};

use futures::future::try_join_all;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::command::channel::stop::{COMMAND_STOP_WAIT, StoppedCommandParties};
use sidekicks_provider::command::helper_background::HelperBackgroundParams;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::RespondToRequestParams;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::native_helpers::HelperMessage;
use sidekicks_provider::driver::run_control::{
    AnswerProviderChoiceParams, AnswerProviderChoiceResult, PauseRunParams, ResumeRunOutcome,
    ResumeRunParams, SteerRank, WithdrawQueuedMessageParams, WithdrawQueuedMessageResult,
};
use sidekicks_provider::driver::session_control::{ResumedRequests, ResumedRunHalt};
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::lenient_object;
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::port::edit_checkpoint::EditCheckpoint;
use sidekicks_provider::port::running_command_publisher::{
    CommandStopCause, RunningCommandStart, StopCommandParams,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use crate::ClaudeDriver;
use crate::attachments::compose_claude_attachment_blocks;
use crate::delivery::commands::{ClaudeCommandChannels, ClaudeHeldCommand, ClaudeTaskOwner};
use crate::delivery::dialogs::{ClaudeDialogSession, ClaudeProviderDialogs};
use crate::delivery::requests::ClaudeInboundRequests;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::hooks::callbacks::helper_calls::answer_released_callbacks;
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::pause::ClaudeRunPauses;
use crate::intervention::{
    ClaudeInterventions, interrupt_claude_turn, no_live_run, request_claude_background_task,
    stop_on_cut_write,
};
use crate::run::routes::{ClaudeChildRunRoute, ClaudeRunRoute, ClaudeTurnOpener};
use crate::run::start::{
    ClaudeCommandCheck, ClaudeRunStart, claude_attachment_failure, claude_session_unavailable,
};
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionUnavailableReason, ClaudeUnansweredCause, is_unavailable_for,
    record_unheard_claude_failure,
};
use crate::session::state::LiveClaudeSession;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::control::{ClaudeControlRequest, ClaudeControlSubtype};
use crate::session::transport::user_message::{
    ClaudeUserFrame, ClaudeWriteAttempt, ClaudeWriteDelivery, compose_claude_user_frame,
};

mod approval;
mod lead_writes;

#[derive(Default, serde::Deserialize)]
struct CancelAsyncMessageReply {
    #[serde(default, deserialize_with = "read_lenient")]
    cancelled: Option<bool>,
}

/// What a choice Claude Code holds a run on is settled for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeChoiceSettling {
    /// An interrupt or an undo is about to go, a refusal's end recorded by the dialogs.
    Interrupt,
    /// A person's interrupt is about to go, a refusal's end written by the run engine with it.
    PersonInterrupt,
    /// A message the person sent is about to go.
    QueuedMessage,
}

/// A message write that failed: how far it got, and the error its caller answers with.
pub(super) struct ClaudeMessageWriteFailure {
    /// Whether any of the message may have reached the process.
    pub(super) delivery: ClaudeWriteDelivery,
    /// `provider.unavailable` for a write that never left, `Internal` for one that may have.
    pub(super) error: DriverError,
}

impl From<ClaudeMessageWriteFailure> for DriverError {
    fn from(failure: ClaudeMessageWriteFailure) -> Self {
        failure.error
    }
}

/// Interrupt, pause, continue, withdraw, background and answers on live Claude runs.
pub(crate) struct ClaudeRunControls {
    /// Starts the session's own runs, and reaches its slots, routes, streams and messages.
    pub(crate) start: ClaudeRunStart,
    /// The choices Claude Code holds a run on.
    pub(crate) dialogs: Arc<ClaudeProviderDialogs<ClaudeStreamDialogPorts>>,
    /// The requests Claude Code holds runs on.
    pub(crate) requests: Arc<ClaudeInboundRequests>,
    /// Every session's pauses, which its hooks answer from.
    pub(crate) pauses: Arc<Mutex<ClaudeRunPauses>>,
    /// The words waiting for each running helper.
    pub(crate) helper_steers: Arc<Mutex<ClaudeHelperSteers>>,
    /// The interventions, which hold the steers a `Send now` keeps back.
    pub(crate) interventions: Arc<ClaudeInterventions>,
    /// Every session's command channels, which find a command run by a process apart from the
    /// session's own.
    pub(crate) command_channels: Arc<ClaudeCommandChannels>,
    /// The copy kept before each edit a continued helper's held call makes, once registered.
    pub(crate) edit_checkpoint: Arc<PortRegistration<Arc<dyn EditCheckpoint>>>,
    /// The windows of the commands a continued helper's held calls run with no wrapper.
    pub(crate) command_windows: Arc<ClaudeCommandWindows>,
}

lenient_object!(CancelAsyncMessageReply);

// An event for the original task can confirm a move independently of a missing receipt.
// A refusal, explicit negative result or failed write still reaches the caller.
fn confirmed_move(
    receipt: Result<bool, ClaudeSessionError>,
    has_backgrounded: impl FnOnce() -> bool,
) -> Result<bool, DriverError> {
    if matches!(
        receipt,
        Err(ClaudeSessionError::Unanswered {
            cause: ClaudeUnansweredCause::MalformedReply | ClaudeUnansweredCause::Deadline,
            ..
        })
    ) && has_backgrounded()
    {
        return Ok(true);
    }
    receipt.map_err(DriverError::from)
}

/// Takes back `message_uuid`, a message written onto `live`'s process that Claude Code has not
/// read yet; answers whether it was taken back, `false` once Claude Code had read it. Fails as the
/// request fails.
pub(crate) async fn cancel_written_message(
    live: &LiveClaudeSession,
    message_uuid: &str,
) -> Result<bool, DriverError> {
    let answer = live
        .channel
        .send_control_request(ClaudeControlRequest::CancelAsyncMessage {
            message_uuid: message_uuid.to_owned(),
        })
        .await?;
    let reply: CancelAsyncMessageReply = answer
        .response
        .and_then(|response| serde_json::from_str(response.get()).ok())
        .unwrap_or_default();
    reply.cancelled.ok_or_else(|| {
        ClaudeSessionError::Unanswered {
            subtype: ClaudeControlSubtype::CancelAsyncMessage,
            cause: ClaudeUnansweredCause::MalformedReply,
        }
        .into()
    })
}

/// The session a choice is settled on, as the dialogs read it.
pub(crate) fn claude_dialog_session<'a>(
    live: &'a LiveClaudeSession,
    running_model: &'a str,
) -> ClaudeDialogSession<'a> {
    ClaudeDialogSession {
        session_id: live.session_id,
        channel: &*live.channel,
        running_model,
        offered_models: &live.initialize.models,
        provider_account_id: live.admitted_provider_account_id(),
    }
}

/// Settles the choice `run_id` is held on before an interrupt or a message goes, what it delivers
/// in its place among the session's frames; answers whether a refusal's cancel took the place of
/// what goes, its end the run engine's on a person's interrupt. Fails as the dialogs' cancel fails.
pub(crate) async fn settle_claude_choice(
    dialogs: &ClaudeProviderDialogs<ClaudeStreamDialogPorts>,
    live: &LiveClaudeSession,
    run_id: RunId,
    settling: ClaudeChoiceSettling,
) -> Result<bool, DriverError> {
    let running_model = lock(&live.settings).running_model.clone();
    let session = claude_dialog_session(live, &running_model);
    match settling {
        ClaudeChoiceSettling::Interrupt => {
            dialogs.settle_for_interrupt(&session, run_id, true).await
        }
        ClaudeChoiceSettling::PersonInterrupt => {
            dialogs.settle_for_interrupt(&session, run_id, false).await
        }
        ClaudeChoiceSettling::QueuedMessage => {
            dialogs.settle_for_queued_message(&session, run_id).await
        }
    }
}

impl ClaudeRunControls {
    /// Recheck the process and route just before interrupting. The current run can
    /// still have its earlier binding when Claude kept the same process.
    pub(crate) async fn halt_resumed_run(
        &self,
        halt: ResumedRunHalt,
    ) -> Result<ResumedRequests, DriverError> {
        let session_id = halt.binding.session_id;
        let run_id = halt.run_id;
        let live = self.start.live_session(session_id)?;
        let owns =
            |id: &RuntimeBindingId| id == &halt.binding.binding_id || id == &halt.recorded_binding;
        if live
            .resumed_binding_id
            .as_ref()
            .is_some_and(|id| id != &halt.binding.binding_id)
        {
            return Err(no_live_run(run_id).into());
        }
        if halt.interrupt {
            match (self.start.routes.route_of(run_id), halt.subagent_id) {
                (
                    Some(ClaudeRunRoute::Lead {
                        session_id: owner,
                        binding_id,
                    }),
                    None,
                ) if owner == session_id && owns(&binding_id) => {
                    self.interrupt_lead(&live, run_id).await?;
                }
                (Some(ClaudeRunRoute::Child(child)), Some(id))
                    if child.session_id == session_id
                        && child.agent_id == id
                        && owns(&child.binding_id) =>
                {
                    self.interventions.interrupt_helper(run_id, &child).await?;
                }
                _ => return Err(no_live_run(run_id).into()),
            }
        }
        if !self.start.is_live(&live) {
            return Err(no_live_run(run_id).into());
        }
        Ok(ResumedRequests {
            interrupted: halt.interrupt,
            ..self.requests.retained_requests(session_id, run_id)
        })
    }

    /// Stops the run's turn with Claude Code's `interrupt`, its turn end then delivered
    /// `interrupted`; a refusal Claude Code holds the run on is settled `cancelled` instead, which
    /// ends the run refused, and a run apart from the session's process stops with that process.
    /// Fails `NoLiveRun` with no live run and `ControlRequestRefused` when Claude Code refuses.
    pub(crate) async fn interrupt_run(&self, run_id: RunId) -> Result<(), DriverError> {
        if self.start.routes.stop_apart_run(run_id, false) {
            return Ok(());
        }
        let route = self.start.routes.route_of(run_id);
        if let Some(ClaudeRunRoute::Child(child)) = &route {
            self.interventions.interrupt_helper(run_id, child).await?;
            return Ok(());
        }
        let live = self.start.live_session_for_run(run_id)?;
        self.interrupt_lead(&live, run_id).await
    }

    async fn interrupt_lead(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
    ) -> Result<(), DriverError> {
        let Some(target) = self.interventions.prepare_lead_interrupt(live, run_id)? else {
            return Ok(());
        };
        if !settle_claude_choice(&self.dialogs, live, run_id, ClaudeChoiceSettling::Interrupt)
            .await?
        {
            interrupt_claude_turn(&self.start, live, run_id, target.current.clone()).await?;
        }
        self.interventions
            .clear_interrupted_pause(live.session_id, &target);
        Ok(())
    }

    // A paused lead can have given up its turn but keeps its binding. A missing
    // helper binding never confers control over the lead.
    fn pause_target(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        pauses: &ClaudeRunPauses,
    ) -> Result<Option<ClaudeChildRunRoute>, DriverError> {
        let session_id = live.session_id;
        let routes = &self.start.routes;
        let paused = pauses.lead_pause(&session_id).map(|id| **id);
        match routes.route_of(run_id) {
            Some(ClaudeRunRoute::Lead {
                session_id: bound, ..
            }) if bound == session_id
                && paused.is_none_or(|owner| owner == run_id)
                && (routes
                    .lead_run_on(session_id)
                    .is_some_and(|lead| lead.run_id == run_id)
                    || (routes.owns_idle_lead(session_id, run_id) && paused == Some(run_id))) =>
            {
                Ok(None)
            }
            Some(ClaudeRunRoute::Child(route))
                if self.start.helper_control(live, run_id, &route).is_some()
                    && pauses
                        .helper_stop_reason(&session_id, route.agent_id.as_str())
                        .is_none() =>
            {
                Ok(Some(route))
            }
            _ => Err(claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveRun,
                session_id,
                Some(run_id),
            )
            .into()),
        }
    }

    /// Pauses the lead run or a helper's child run from its next step on; the pause takes effect
    /// at the run's next hook, which reports it. Fails `NoLiveSession` with no live session.
    pub(crate) fn pause_run(&self, params: &PauseRunParams) -> Result<(), DriverError> {
        let live = self.start.live_session(params.session_id)?;
        let mut pauses = lock(&self.pauses);
        if !self.start.is_live(&live) {
            return Err(no_live_run(params.run_id).into());
        }
        match self.pause_target(&live, params.run_id, &pauses)? {
            Some(route) => {
                pauses.pause_helper(&params.session_id, route.agent_id.as_str());
            }
            None => {
                pauses.pause_lead(&params.session_id, &params.run_id);
            }
        }
        Ok(())
    }

    /// Continues a run with the messages that waited for it. A helper's held calls are answered,
    /// with the messages as the person's words when there are any, each file a line naming its
    /// path; the lead's waiting messages go as user messages with their files, the first starting
    /// its next turn when its last one ended on the pause, after Claude Code's continuation words
    /// where the continue owes them; a turn Claude Code started by itself whose run is opening is
    /// waited out, within the request deadline. Fails `NoLiveSession`, `SessionTurnInFlight` while
    /// another turn holds the session, as the files' read fails before anything is sent, with the
    /// run's refusal for a lead's picture Claude Code refuses,
    /// `session.message.resetRefused` with nothing written for a lead's message that would reset
    /// the session, and as a write fails. Answers whether the run's pause lost a held call, `false`
    /// where the run was not held.
    pub(crate) async fn resume_run(
        &self,
        params: ResumeRunParams,
    ) -> Result<ResumeRunOutcome, DriverError> {
        let live = self.start.live_session(params.session_id)?;
        let session_id = params.session_id;
        let attachments = &*self.start.attachments;
        let helper = self.pause_target(&live, params.run_id, &lock(&self.pauses))?;
        if let Some(route) = helper {
            if !params.messages.is_empty() {
                return self
                    .interventions
                    .steer_helper(params.run_id, &route, params.messages, SteerRank::NextStep)
                    .await;
            }
            let resumed = {
                let mut pauses = lock(&self.pauses);
                if self
                    .start
                    .helper_control(&live, params.run_id, &route)
                    .is_none()
                    || pauses
                        .helper_stop_reason(&session_id, route.agent_id.as_str())
                        .is_some()
                {
                    return Err(claude_session_unavailable(
                        ClaudeSessionUnavailableReason::NoLiveRun,
                        session_id,
                        Some(params.run_id),
                    )
                    .into());
                }
                pauses.resume_helper(&session_id, route.agent_id.as_str(), None)
            };
            let is_hold_lost = answer_released_callbacks(
                (
                    self.edit_checkpoint.port(),
                    self.start
                        .streams
                        .get(session_id)
                        .map(|stream| (stream, &self.start)),
                ),
                &self.command_windows,
                &*live.channel,
                (&session_id, route.agent_id.as_str(), &self.pauses),
                live.process_identity,
                &live.admitted_provider_account_id(),
                resumed,
            )
            .await;
            return Ok(ResumeRunOutcome { is_hold_lost });
        }
        // Check the whole batch before reserving messages and again when the turn
        // becomes available. The process can update its commands during either wait.
        let commands: Vec<_> = params
            .messages
            .iter()
            .map(|message| ClaudeCommandCheck::read(message.content.as_str(), false))
            .collect();
        let check_batch = || commands.iter().try_for_each(|command| command.check(&live));
        check_batch()?;
        let blocks = try_join_all(params.messages.iter().map(|message| {
            compose_claude_attachment_blocks(attachments, &session_id, &message.attachments)
        }))
        .await
        .map_err(|error| claude_attachment_failure(&live, error))?;
        // Complete all fallible reservations before releasing the pause or writing
        // any of the batch. A resumed item can have been withdrawn earlier.
        let mut dispatches = Vec::with_capacity(params.messages.len());
        for message in &params.messages {
            dispatches.push(self.start.prepare_message(session_id, message.id).await?);
        }
        // The run holds the session's turn again, so the turn its messages start ends on its
        // route; while another run or a command holds it, the messages would land in that turn. A
        // run that already holds a turn Claude Code opened takes it as the daemon's.
        if params.is_continuation_owed || !params.messages.is_empty() {
            self.start
                .hold_after_claude_code_opening(session_id, || {
                    if let Err(refusal) = check_batch() {
                        return Ok(Err(refusal));
                    }
                    self.start
                        .routes
                        .hold_turn_again(params.run_id, ClaudeTurnOpener::Daemon)
                        .map(Ok)
                })
                .await
                .map_err(|_refused| {
                    DriverError::from(claude_session_unavailable(
                        ClaudeSessionUnavailableReason::SessionTurnInFlight,
                        session_id,
                        Some(params.run_id),
                    ))
                })??;
        }
        // A fork or a close that took the slot during the files' read leaves no hold here.
        self.start.refuse_unless_live(&live, params.run_id)?;
        let is_hold_lost = {
            let mut pauses = lock(&self.pauses);
            if self.pause_target(&live, params.run_id, &pauses)?.is_some() {
                return Err(claude_session_unavailable(
                    ClaudeSessionUnavailableReason::NoLiveRun,
                    session_id,
                    Some(params.run_id),
                )
                .into());
            }
            pauses.resume_lead(&session_id)
        };
        if params.is_continuation_owed {
            self.write_continuation_words(&live, params.run_id).await?;
        }
        let batch = params.messages.into_iter().zip(blocks).zip(commands);
        for (index, ((message, attachment_blocks), command)) in batch.enumerate() {
            let dispatch = dispatches[index];
            lock(&self.start.prompts).bind_dispatch(session_id, dispatch);
            let mut frame = compose_claude_user_frame(
                &OutboundText {
                    text: message.content.into_string(),
                    origin: OutboundTextOrigin::HumanText,
                },
                dispatch.provider_id.to_string(),
                attachment_blocks,
            );
            if !matches!(command, ClaudeCommandCheck::Ordinary) {
                frame.continuation = command.guard(
                    &self.start,
                    &live,
                    Some(params.run_id),
                    self.settle_guarded_message(session_id, &frame.uuid),
                );
            }
            let written = self.write_message(&live, params.run_id, frame, false).await;
            if let Err(failure) = written {
                let uncertain = index
                    + usize::from(matches!(
                        failure.delivery,
                        ClaudeWriteDelivery::Indeterminate
                    ));
                return Err(self.start.interrupted_batch(
                    session_id,
                    &dispatches,
                    uncertain,
                    failure.error,
                ));
            }
        }
        Ok(ResumeRunOutcome { is_hold_lost })
    }

    /// Takes back a steer: one held behind a `Send now` is withdrawn with nothing sent; one
    /// written is `Withdrawn` before Claude Code read it, a run that went on to its next turn for
    /// that message alone then ending, and `AlreadyDelivered` once it had. Fails `NoLiveSession`
    /// and as the request fails.
    pub(crate) async fn withdraw_queued_message(
        &self,
        params: &WithdrawQueuedMessageParams,
    ) -> Result<WithdrawQueuedMessageResult, DriverError> {
        if matches!(
            self.start.routes.route_of(params.run_id),
            Some(ClaudeRunRoute::Child(_))
        ) {
            return Ok(
                if lock(&self.helper_steers).withdraw(params.run_id, &params.client_idempotency_key)
                {
                    WithdrawQueuedMessageResult::Withdrawn {}
                } else {
                    WithdrawQueuedMessageResult::AlreadyDelivered {}
                },
            );
        }
        if self
            .interventions
            .withdraw_held(params.session_id, &params.client_idempotency_key)
        {
            return Ok(WithdrawQueuedMessageResult::Withdrawn {});
        }
        let live = self.start.live_session(params.session_id)?;
        let message = self
            .start
            .restarts
            .ports
            .message_taken
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?
            .written_messages(params.session_id, vec![params.client_idempotency_key])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| DriverError::Internal("the queued message has no dispatch".into()))?;
        let message_uuid = message.provider_id.to_string();
        if !cancel_written_message(&live, &message_uuid).await? {
            return Ok(WithdrawQueuedMessageResult::AlreadyDelivered {});
        }
        let written_run_id =
            lock(&self.start.prompts).record_dropped(params.session_id, &message_uuid);
        if let (Some(run_id), Some(stream)) =
            (written_run_id, self.start.streams.get(params.session_id))
        {
            stream.release_carried_turn(run_id);
        }
        Ok(WithdrawQueuedMessageResult::Withdrawn {})
    }

    /// Answer the lead's or helper's held request using its service admission key.
    /// Fails `NoLiveRun` and as the requests' answer fails.
    pub(crate) async fn respond_to_request(
        &self,
        params: RespondToRequestParams,
    ) -> Result<(), DriverError> {
        let live = self.start.live_session_for_run(params.run_id)?;
        self.requests
            .respond(&live, params.run_id, &params.request_id, params.response)
            .await?;
        Ok(())
    }

    /// Sends the person's answer to a choice a run is held on. Fails `NoLiveSession` and as the
    /// dialogs' answer fails.
    pub(crate) async fn answer_provider_choice(
        &self,
        params: &AnswerProviderChoiceParams,
    ) -> Result<AnswerProviderChoiceResult, DriverError> {
        let live = self.start.live_session(params.session_id)?;
        let running_model = lock(&live.settings).running_model.clone();
        self.dialogs
            .answer(&claude_dialog_session(&live, &running_model), params)
            .await
    }

    /// Stops a running command with Claude Code's `stop_task` to the process that runs it, the
    /// session's own or one apart from it such as a staged review's, then through its wrapper's
    /// channel to the wrapper and every party under it, answering once Claude Code acknowledged
    /// the stop, with the parties the wrapper's stop reached. The command's row ends on the task's
    /// own notification; for the person's stop the run that started it is then told the person
    /// stopped it, and an undo's tells no run, since the undo cuts its turns. Fails
    /// `NoLiveSession`, as Claude Code refuses or the request fails, and as the wrapper's stop
    /// cannot be written; a request whose write was cut stops that process first.
    pub(crate) async fn stop_command(
        &self,
        params: &StopCommandParams,
    ) -> Result<StoppedCommandParties, DriverError> {
        let StopCommandParams { command, cause } = params;
        let task_id = command.command_id.as_str();
        let stop = || ClaudeControlRequest::StopTask {
            task_id: task_id.to_owned(),
        };
        // Read before the stop, whose notification ends the row and lets its wrapper go, so the
        // processes of the wrapper and of each party under it are pinned while they still run.
        let wrapper = self
            .command_channels
            .command_output
            .port()
            .and_then(|sets| sets.command_wrapper(command));
        let wrapper = match wrapper {
            Some((channel, party)) => channel
                .prepare_stop(party)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
            None => None,
        };
        let (process, held) = self.command_target(command).ok_or_else(|| {
            claude_session_unavailable(
                ClaudeSessionUnavailableReason::NoLiveRun,
                command.session_id,
                Some(command.run_id),
            )
        })?;
        if let Err(error) = process.send_control_request(stop()).await {
            stop_on_cut_write(&*process, &error).await;
            return Err(error.into());
        }
        // After the stop Claude Code answered, so the task is marked stopped before its shell ends.
        let parties = match wrapper {
            Some(parties) => parties
                .stop(COMMAND_STOP_WAIT)
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?,
            None => StoppedCommandParties::default(),
        };
        if *cause == CommandStopCause::Person {
            self.tell_command_stopped(command.session_id, &held, &process)
                .await;
        }
        Ok(parties)
    }

    // Resolve the process that owns this exact task, including a staged review.
    fn command_target(
        &self,
        params: &RunningCommandStart,
    ) -> Option<(Arc<dyn ClaudeProcessChannel>, ClaudeHeldCommand)> {
        let task_id = params.command_id.as_str();
        let matches_start = |held: &ClaudeHeldCommand| params.identifies(&held.start);
        if let Some(apart) =
            self.command_channels
                .apart_command(params.session_id, task_id, matches_start)
        {
            return Some((apart.process, apart.command));
        }
        let live = self.start.slots.live_session(params.session_id)?;
        let held = self
            .start
            .streams
            .get(params.session_id)?
            .held_command(task_id)
            .filter(matches_start)?;
        let (ClaudeTaskOwner::Lead(account) | ClaudeTaskOwner::Helper(account, _)) = &held.owner
        else {
            return None;
        };
        live.account
            .admission()
            .filter(|(_, current)| current.ptr_eq(account))?;
        self.start
            .is_live(&live)
            .then(|| (Arc::clone(&live.channel), held))
    }

    /// Move a foreground command through the process running its tool call. A provider task
    /// update can confirm a missing receipt only while that exact command is still running.
    pub(crate) async fn move_command_to_background(
        &self,
        params: &RunningCommandStart,
    ) -> Result<bool, DriverError> {
        let target = || self.command_target(params);
        let Some((process, command)) = target() else {
            return Ok(false);
        };
        let Some(call) = command.start.tool_call_id.as_ref() else {
            return Ok(false);
        };
        if !command.start.can_move_to_background {
            return Ok(false);
        }
        let moved = request_claude_background_task(&*process, call.as_str(), None, None).await;
        confirmed_move(moved, || {
            target().is_some_and(|(current, held)| {
                Arc::ptr_eq(&process, &current) && command.moved(&held)
            })
        })
    }

    /// Moves a helper a thread of the session waits on to the background through the tool call that
    /// started it, and answers whether it moved: `false` for a helper no thread waits on, already
    /// in the background or finished. A replacement helper cannot receive the original request.
    pub(crate) async fn move_helper_to_background(
        &self,
        params: &HelperBackgroundParams,
    ) -> Result<bool, DriverError> {
        let session = params.session_id;
        let helper = params.subagent_id.as_str();
        let live = self.start.live_session(session)?;
        let routes = &self.start.routes;
        let Some((child_run, route)) = routes.child_route_for(session, helper) else {
            return Ok(false);
        };
        if route.is_refused || route.parent_run_id != params.run_id {
            return Ok(false);
        }
        let Some(tool_use_id) = self.interventions.awaited_helper_call(session, helper) else {
            return Ok(false);
        };
        let Some(current) = self.start.helper_control(&live, child_run, &route) else {
            return Ok(false);
        };
        let interventions = Arc::clone(&self.interventions);
        let target = route.agent_id.clone();
        let call = tool_use_id.clone();
        let guard = Arc::new(move || {
            current()
                && interventions
                    .awaited_helper_call(session, target.as_str())
                    .as_ref()
                    == Some(&call)
        });
        let moved =
            request_claude_background_task(&*live.channel, &tool_use_id, Some(guard), None).await;
        confirmed_move(moved, || route.backgrounded.get().is_some())
    }

    // Tells the run that started the stopped `command` that the person stopped it, in the daemon's
    // own words: a helper at its next tool call, a process apart from the session's own (`apart`)
    // in its running turn, and the lead in its running turn or as its own run while no run holds
    // its turn. The words open no process: with none of the session's live, or the session asleep,
    // the start refuses them, so nothing is written and nothing failed. The stop stands whether or
    // not the words reach it, so a failed write is recorded.
    async fn tell_command_stopped(
        &self,
        session_id: SessionId,
        command: &ClaudeHeldCommand,
        process: &Arc<dyn ClaudeProcessChannel>,
    ) {
        let sentence = command.start.stopped_message();
        let recipient = match &command.owner {
            ClaudeTaskOwner::Apart => None,
            ClaudeTaskOwner::ApartHelper => return,
            ClaudeTaskOwner::Helper(account, invocation) => {
                // A retired helper never falls back to the lead or to a new
                // invocation of the same helper.
                let mut steers = lock(&self.helper_steers);
                let run = command.start.run_id;
                if account.upgrade().is_some()
                    && let Some(ClaudeRunRoute::Child(route)) = self.start.routes.route_of(run)
                    && invocation.ptr_eq(&Arc::downgrade(&route.backgrounded))
                    && route.binding_id == command.start.binding_id
                    && self
                        .start
                        .routes
                        .controls_child(run, session_id, route.agent_id.as_str())
                {
                    steers.push(
                        &route,
                        run,
                        [HelperMessage::narration(sentence)],
                        SteerRank::NextStep,
                    );
                }
                return;
            }
            ClaudeTaskOwner::Lead(account) => {
                let Some(live) = self
                    .start
                    .slots
                    .live_session(session_id)
                    .filter(|live| Arc::ptr_eq(&live.channel, process))
                else {
                    return;
                };
                Some(crate::run::start::ClaudeNarrationTarget {
                    owner: Arc::downgrade(&live),
                    account: account.clone(),
                })
            }
        };
        let text = OutboundText {
            text: sentence,
            origin: OutboundTextOrigin::SystemNarration,
        };
        let told = if recipient.is_none() {
            let frame = compose_claude_user_frame(&text, mint_uuid_v7().to_string(), Vec::new());
            match process.write_user_frame(frame).await {
                ClaudeWriteAttempt::Written => Ok(()),
                ClaudeWriteAttempt::Failed { cause, .. } => {
                    Err(ClaudeSessionError::InputUnwritable(cause).into())
                }
            }
        } else {
            let message_uuid = mint_uuid_v7().to_string();
            let written = self
                .start
                .retry_after_turn_change(session_id, || {
                    self.write_to_lead_once(
                        session_id,
                        text.clone(),
                        message_uuid.clone(),
                        recipient.clone(),
                        None,
                    )
                })
                .await;
            match written {
                Err(error)
                    if is_unavailable_for(
                        &error,
                        ClaudeSessionUnavailableReason::NoLiveSession,
                    ) =>
                {
                    Ok(())
                }
                written => written,
            }
        };
        if let Err(error) = told {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProcessReportFailed,
                session_id,
                "the stopped command's message",
                &error,
            );
        }
    }

    /// Writes one message for `run_id`, a steer into its running turn or not, recorded before the
    /// write since Claude Code may report it taken first; a write that never left is dropped again,
    /// a run carried over for it let go, and fails `provider.unavailable`, and one that may have
    /// left fails `Internal`, each failure saying how far the write got.
    pub(super) async fn write_message(
        &self,
        live: &LiveClaudeSession,
        run_id: RunId,
        frame: ClaudeUserFrame,
        is_steer: bool,
    ) -> Result<(), ClaudeMessageWriteFailure> {
        let session_id = live.session_id;
        let message_uuid = frame.uuid.clone();
        let is_continue = frame.continuation.is_some();
        lock(&self.start.prompts).record_written(session_id, run_id, &message_uuid, is_steer);
        let (delivery, cause) = match self.start.write_follow_up(live, frame).await {
            ClaudeWriteAttempt::Written => return Ok(()),
            ClaudeWriteAttempt::Failed { delivery, cause } => (delivery, cause),
        };
        let error = match delivery {
            ClaudeWriteDelivery::Unsent => {
                // A turn end read while the write ran may have carried the run over for it alone.
                if !is_continue
                    && lock(&self.start.prompts)
                        .record_dropped(session_id, &message_uuid)
                        .is_some()
                    && let Some(stream) = self.start.streams.get(session_id)
                {
                    stream.release_carried_turn(run_id);
                }
                ClaudeSessionError::InputUnwritable(cause).into()
            }
            ClaudeWriteDelivery::Indeterminate => DriverError::Internal(Box::new(cause)),
        };
        Err(ClaudeMessageWriteFailure { delivery, error })
    }
}

impl ClaudeDriver {
    /// The command channel follows its binding, independent of the lead's live process.
    pub(crate) fn command_parts(
        &self,
        session_id: SessionId,
        binding_id: &RuntimeBindingId,
    ) -> Result<Arc<crate::lifecycle::ClaudeSessionParts>, DriverError> {
        self.agents
            .for_binding(binding_id)
            .or_else(|| self.composed_parts().cloned())
            .ok_or_else(|| {
                claude_session_unavailable(
                    ClaudeSessionUnavailableReason::NoLiveSession,
                    session_id,
                    None,
                )
                .into()
            })
    }
}
