//! Every frame a Claude Code session's process wrote becomes the run engine's deliveries, on the
//! session's own task and in frame order, on the binding of the run holding the session's turn:
//! the turn's opening, its markers, its message and tool rows, the text and thinking Claude Code
//! streams as stored pieces of their message, the provider's status, warnings and model switches,
//! a helper's child run, the turn's end, the session's running commands, the usage each thread
//! spent, what the working line and the context ring read, and each message another session sent.
//! A call's tool result, its refusal and its background task's end close its command's window.
//! A compaction's frames are read whoever holds the turn, and the session's own `/compact`'s turn
//! is read whole; any other frame of a turn no daemon run holds is recorded and dropped, a peer
//! message published first.

use std::error::Error;
use std::str::FromStr;
use std::sync::Mutex;

use serde_json::{Map, Value};
use sidekicks_contracts::event::usage::ModelRerouteScope;
use sidekicks_contracts::run::failure_cause::TooLongTurnCutFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::events::{
    ProviderWarningSource, SessionNotice, SessionNoticePostedPayload,
};
use sidekicks_contracts::session::events::SessionProviderStatusReportedPayload;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::port::running_command_publisher::RunningCommandPublisher as _;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{
    DeliveryBinding, InboundDelivery, LateAppendableRow, RunMarker,
};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_provider::thread_frame_router::ThreadFrameRoute;
use sidekicks_std::mutex_lock::lock;
use tokio::time::Instant;

use self::body::{ClaudeFrameBody, read_frame_members};
use self::compaction::ClaudeCompactionFrame;
use self::dependencies::ClaudeStreamDependencies;
pub(crate) use self::session::CLAUDE_LOGIN_REFUSAL;
use self::tasks::ClaudeExitHolds;
use crate::DESCRIPTOR;
use crate::capabilities::without_larger_window_mark;
use crate::delivery::messages::ClaudeMessageFrame;
use crate::delivery::peer_arrival::read_peer_arrival;
use crate::delivery::system::{
    is_claude_goal_check_cap, read_claude_api_retry, read_claude_model_reroute,
    read_claude_provider_status, read_claude_refusal_without_fallback, read_claude_warning,
    read_claude_worker_shutdown_reason,
};
use crate::delivery::turn_end::{
    ClaudeTerminalReason, is_claude_task_notification_result, too_long_cut_failure,
};
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::rate_limit_windows::read_claude_quota_windows;
use crate::run::routes::ClaudeBoundRun;
use crate::session::arrivals::ClaudeRoutedFrame;
use crate::session::context_reading::claude_exceeded_window_row;
use crate::spent_retries_signal::classify_claude_spent_retries;

mod backgrounded;
mod body;
mod compaction;
pub(crate) mod daemon_ends;
pub(crate) mod dependencies;
mod goals;
mod helper_messages;
mod helper_runs;
mod message_frames;
mod notes;
pub(crate) mod resumed_conversation;
pub(crate) mod resumes;
mod rows;
mod run_end;
mod session;
mod taken_messages;
mod tasks;

pub(crate) use self::session::{ClaudeFirstRequest, ClaudeSessionStream, ClaudeSessionStreams};
/// What a frame left for the session's task to do beyond its deliveries.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeFrameAfter {
    /// The model the session moved to for the rest of it, which every later process starts on.
    pub(crate) running_model: Option<String>,
    /// The run whose turn did not fit the context window even after compaction, whose message
    /// Claude Code keeps until it is cut, and whose failure the stream keeps for that cut.
    pub(crate) too_long_run: Option<RunId>,
    /// A context read the frame calls for, with the run whose turn, compaction or model switch it
    /// follows; `Some(None)` after `system/init` and a compaction no run led, which follow no run.
    #[expect(
        clippy::option_option,
        reason = "a frame that calls for no read differs from one whose read follows no run"
    )]
    pub(crate) context_read: Option<Option<ClaudeBoundRun>>,
    /// The frame was a `result` the reader read as ending the turn that the stream set aside, so
    /// the settlement the reader queued behind it does not run.
    pub(crate) is_turn_end_set_aside: bool,
    /// The frame was Claude Code's drop of the session's own `/compact` before its turn started,
    /// which let the command's hold on the turn go with no turn of its own to settle.
    pub(crate) is_command_hold_released: bool,
}

/// Turns each delivered frame of every session into the run engine's deliveries.
pub(crate) struct ClaudeDeliveryStream {
    dependencies: ClaudeStreamDependencies,
}

impl ClaudeDeliveryStream {
    /// A stream delivering through `dependencies`.
    pub(crate) fn new(dependencies: ClaudeStreamDependencies) -> Self {
        Self { dependencies }
    }

    // Whether the turn a `result` read now would end is one the daemon's own input holds: a run
    // the daemon opened holds the turn, and the stream has no turn open or has that run's open. A
    // turn a `system/init` Claude Code wrote by itself opened is not, even with a command waiting.
    fn is_daemon_turn_open(&self, session: &ClaudeSessionStream) -> bool {
        let routes = &self.dependencies.routes;
        let open = session.lock().turn.as_ref().map(|turn| turn.run_id);
        routes.is_turn_held_by_daemon(session.session_id)
            && open.is_none_or(|run_id| {
                routes
                    .lead_run_on(session.session_id)
                    .is_some_and(|lead| lead.run_id == run_id)
            })
    }

    /// Takes one frame the reader routed off `session`'s process, whole and untrusted, on the
    /// session's task. Only a frame the router projects, routes with no identity or carves out as
    /// a helper's request is delivered; what routing read off any frame (a helper's start or end,
    /// the usage it metered, a settled output speed) is delivered whatever its route, and a
    /// helper's own calls and tasks are read for the session's running commands.
    /// `is_reviewed` says the session runs reviewed, whose turn end captures the reviewer's blocks.
    pub(crate) async fn take_frame(
        &self,
        session: &ClaudeSessionStream,
        routed: ClaudeRoutedFrame,
        is_reviewed: bool,
    ) -> ClaudeFrameAfter {
        let ClaudeRoutedFrame {
            frame,
            routed,
            is_turn_ending,
            turn_at_read,
        } = routed;
        let mut after = ClaudeFrameAfter::default();
        self.land_continued(session).await;
        if let Some(settled) = routed.settled_output_speed
            && let Err(error) = self
                .dependencies
                .engine
                .record_settled_output_speed(session.session_id, settled.run_id, settled.state)
                .await
        {
            report_engine_failure(session, "the settled output speed", &*error);
        }
        for emission in routed.helper_lifecycle {
            self.deliver_helper_lifecycle(
                session,
                turn_at_read.lead.clone(),
                frame.observation.subagent_lifecycle.as_ref(),
                emission,
            )
            .await;
        }
        if let Some(helper_id) = &frame.observation.backgrounded_helper_id {
            self.move_helper_to_background(session, helper_id).await;
        }
        self.record_metered(session, turn_at_read.lead.as_ref(), routed.metered)
            .await;
        let frame_kind = frame.observation.frame_kind.as_str();
        // The router quarantined every kind the census leaves out, but a `result`, before it came
        // here.
        let Some(kind) = ClaudeWireFrameKind::read(frame_kind) else {
            return after;
        };
        // Session notices and hook events have their own readers. A running token estimate
        // carries no transcript text and must never be added to the provider's usage totals.
        if matches!(
            kind,
            ClaudeWireFrameKind::SystemSessionTitleChanged
                | ClaudeWireFrameKind::SystemCommandsChanged
                | ClaudeWireFrameKind::SystemThinkingTokens
                | ClaudeWireFrameKind::SystemHookStarted
                | ClaudeWireFrameKind::SystemHookProgress
                | ClaudeWireFrameKind::SystemHookResponse
        ) {
            return after;
        }
        let is_helper_frame = matches!(routed.route, ThreadFrameRoute::ChildTranscript { .. });
        if !is_helper_frame
            && !matches!(
                routed.route,
                ThreadFrameRoute::Project
                    | ThreadFrameRoute::RouteConnectionScoped
                    | ThreadFrameRoute::CarveOutInteractiveRequest { .. }
            )
        {
            return after;
        }
        // A command or tool-server task, the lead's or a helper's, may end after its turn did.
        if kind.is_task() {
            let run_id = turn_at_read.lead.as_ref().map(|lead| lead.run_id);
            self.take_task_frame(session, &kind, frame_kind, &frame.text, turn_at_read.lead)
                .await;
            if session.is_independent_agent
                && kind == ClaudeWireFrameKind::SystemBackgroundTasksChanged
                && let Some(run_id) = run_id
            {
                self.release_carried_turn(session, run_id).await;
            }
            return after;
        }
        // Each frame is parsed once: a message into the members its rows read, a streamed piece
        // by its own reader, and any other frame, all small, into its top-level members.
        let body = if matches!(
            kind,
            ClaudeWireFrameKind::Assistant | ClaudeWireFrameKind::User
        ) {
            match serde_json::from_str::<ClaudeMessageFrame>(&frame.text) {
                Ok(message) => ClaudeFrameBody::Message(message),
                Err(_) => return after,
            }
        } else if kind == ClaudeWireFrameKind::StreamEvent {
            ClaudeFrameBody::StreamEvent
        } else {
            match read_frame_members(&frame.text) {
                Some(members) => ClaudeFrameBody::Members(members),
                None => return after,
            }
        };
        self.close_command_windows(session, &kind, &body);
        self.read_resume_frame(session, &kind, &routed.route, &body, &turn_at_read)
            .await;
        if let ThreadFrameRoute::ChildTranscript { child_thread_id } = &routed.route {
            self.take_helper_message(session, child_thread_id, &kind, &frame.observation, body)
                .await;
            return after;
        }
        let (members, message) = match body {
            ClaudeFrameBody::Members(members) => (members, None),
            ClaudeFrameBody::Message(message) => (Map::new(), Some(message)),
            ClaudeFrameBody::StreamEvent => (Map::new(), None),
        };
        // Plugin installs can finish outside a turn. Their error text may contain private data.
        if kind == ClaudeWireFrameKind::SystemPluginInstall {
            if read_non_empty_string(&members, "status") == Some("failed") {
                tracing::warn!("Claude Code reported a plugin installation failure");
            }
            return after;
        }
        if kind == ClaudeWireFrameKind::SystemSessionStateChanged {
            if session.is_independent_agent
                && let Some(lead) = turn_at_read.lead
            {
                let is_idle = read_non_empty_string(&members, "state") == Some("idle");
                session.lock().idle_agent_run = is_idle.then_some(lead.run_id);
                if is_idle {
                    self.release_carried_turn(session, lead.run_id).await;
                }
            }
            return after;
        }
        let released = session.lock().buffer.flush_expired(Instant::now());
        self.send_rows(session, released, None).await;
        if matches!(
            kind,
            ClaudeWireFrameKind::SystemInit | ClaudeWireFrameKind::SystemStatus
        ) && let Some(mode) = read_non_empty_string(&members, "permissionMode")
        {
            session
                .permission_mode()
                .note_report(mode, frame_kind, &session.provider_account_id());
        }
        if kind == ClaudeWireFrameKind::CommandLifecycle {
            after.is_command_hold_released =
                self.read_compaction_command_lifecycle(session, &members);
            self.read_command_lifecycle(session, &members).await;
            return after;
        }
        // The account's quota, whichever turn it came on.
        if kind == ClaudeWireFrameKind::RateLimitEvent {
            self.record_quota_windows(session, &members).await;
            return after;
        }
        let is_result = kind.is_result();
        // Claude Code's report of a background task, written with no model turn, opens and ends no
        // turn a run the daemon opened holds, whether the reader found it held or it was taken
        // since, nor the session's own `/compact`'s turn once open; it ends only a turn its own
        // `system/init` opened.
        if is_result
            && is_claude_task_notification_result(&frame.text)
            && (!is_turn_ending
                || self.is_daemon_turn_open(session)
                || session.is_compaction_command_turn_open())
        {
            // Claude Code consumed the notification without needing a model turn.
            if session.is_independent_agent
                && let Some(lead) = &turn_at_read.lead
            {
                let pending = session
                    .lock()
                    .pending_command_notification
                    .take_if(|run_id| *run_id == lead.run_id);
                if pending.is_some() {
                    self.release_carried_turn(session, lead.run_id).await;
                    after.is_turn_end_set_aside = is_turn_ending;
                    return after;
                }
            }
            record_unmapped(
                session,
                &session.unheld_reports,
                frame_kind,
                UNHELD_FRAME_REASON,
            );
            after.is_turn_end_set_aside = is_turn_ending;
            return after;
        }
        // The reader released the turn as it read a turn-ending `result`, so that frame ends the
        // turn the stream opened; any other frame belongs to the run that held the turn as it was
        // read, the reader being ahead of this task. The session's own `/compact`'s turn, known by
        // the uuid Claude Code names it with, is no run's.
        let is_command_turn = session.read_compaction_command_turn(
            &kind,
            &members,
            frame.observation.result_input_uuid,
        );
        let open_turn = is_result
            .then(|| session.lock().turn.clone())
            .flatten()
            .map(|turn| ClaudeBoundRun {
                run_id: turn.run_id,
                binding_id: turn.binding_id,
            });
        let turn = if turn_at_read.lead.is_some() {
            turn_at_read
        } else {
            session.turn_at_read()
        };
        let lead = open_turn.or(turn.lead).filter(|_| !is_command_turn);
        let compaction = ClaudeCompactionFrame {
            kind: &kind,
            frame_kind,
            text: &frame.text,
            members: &members,
            message: message.as_ref(),
            boundary: frame.observation.compaction_boundary,
            lead: lead.as_ref(),
            is_command_turn,
        };
        let is_compaction_summary = self.read_compaction_frame(session, compaction).await;
        let Some(lead) = lead else {
            // A turn no run leads, the session's own `/compact`'s among them, ends as a run's does
            // for the messages it settled.
            if is_result && is_turn_ending {
                session.lock_prompts().note_turn_end(session.session_id);
            }
            // A frame of a turn no daemon run holds, such as one Claude Code started itself
            // whose run never opened; the process's own start and a compaction are still read
            // for the context.
            if matches!(
                kind,
                ClaudeWireFrameKind::SystemInit | ClaudeWireFrameKind::SystemCompactBoundary
            ) {
                after.context_read = Some(None);
            }
            // The compaction's command turn was read whole above, and a summary lands nothing else.
            if is_command_turn || is_compaction_summary {
                return after;
            }
            // A peer message replayed before its turn's `system/init`, which that turn starts with.
            if kind == ClaudeWireFrameKind::User
                && let Some(message) = &message
                && let Some(arrival) = read_peer_arrival(message, session.session_id, None, true)
            {
                let mut readings = session.lock();
                readings.turn_senders.observe(&arrival);
                self.dependencies
                    .hosted
                    .arrivals(message, arrival, &mut readings.peer_turn);
                return after;
            }
            record_unmapped(
                session,
                &session.unheld_reports,
                frame_kind,
                UNHELD_FRAME_REASON,
            );
            return after;
        };
        if let ClaudeWireFrameKind::ResultUnlisted { .. } = kind {
            record_unmapped(
                session,
                &session.unlisted_result_reports,
                frame_kind,
                "a `result` of a subtype the census does not list, or of none, ends its turn as \
                 a failure with Claude Code's own words",
            );
        }
        if is_result
            || matches!(
                kind,
                ClaudeWireFrameKind::Assistant | ClaudeWireFrameKind::User
            )
        {
            session
                .observe_resume_prompt(&lead, &kind, message.as_ref())
                .await;
        }
        let is_model_frame = is_result
            || matches!(
                kind,
                ClaudeWireFrameKind::StreamEvent | ClaudeWireFrameKind::Assistant
            );
        let may_open = is_model_frame
            || turn.opening.as_ref().is_none_or(|opening| {
                opening.permits(
                    message
                        .as_ref()
                        .filter(|frame| frame.is_taken_echo())
                        .and_then(ClaudeMessageFrame::uuid),
                )
            });
        if may_open {
            self.open_turn(session, &lead, is_model_frame).await;
        }
        if may_open && self.dependencies.dialogs.observe_turn_frame(lead.run_id) {
            // An answer no write or check settled reached Claude Code, which runs the turn again.
            let running = RunStateReport {
                expected_state: Some(RunState::WaitingForInput),
                ..RunStateReport::new(
                    lead.run_id,
                    RunStateEntry::Running {
                        execution_posture: None,
                    },
                )
            };
            self.send(
                session,
                InboundDelivery::RunLifecycle {
                    binding: bound(&lead),
                    change: running,
                    turn_end: None,
                    is_daemon_interrupt_end: false,
                },
                Some(frame_kind),
            )
            .await;
        }
        // A compaction's summary is its row's alone, never a message of the turn.
        if is_compaction_summary {
            return after;
        }
        if is_result {
            if is_turn_ending {
                // A run whose turn did not fit the window says so once; its later ends drop.
                let is_too_long_run = session
                    .lock()
                    .too_long_run
                    .as_ref()
                    .is_some_and(|too_long| too_long.run_id == lead.run_id);
                if is_too_long_for_window(&members) && !is_too_long_run {
                    let row = claude_exceeded_window_row(session.session_id, lead.run_id);
                    self.send_row(session, &lead, row, frame_kind).await;
                }
                after.context_read = Some(Some(lead.clone()));
                after.too_long_run = self
                    .end_turn(
                        session,
                        &lead,
                        &Value::Object(members),
                        &kind,
                        routed.route,
                        is_reviewed,
                    )
                    .await;
                session.lock_prompts().note_turn_end(session.session_id);
                session.note_lead_turn_end();
            }
            return after;
        }
        match kind {
            ClaudeWireFrameKind::SystemInit => {
                after.context_read = Some(None);
                {
                    let mut readings = session.lock();
                    // Claude Code reports every member of the command a turn took before the
                    // turn's `system/init`, so a message it takes after is a command of its own.
                    if let Some(turn) = readings.turn.as_mut() {
                        turn.awaited_members.clear();
                    }
                }
                self.mark_initialized(session, &lead, read_non_empty_string(&members, "model"))
                    .await;
            }
            ClaudeWireFrameKind::SystemCompactBoundary => {
                after.context_read = Some(Some(lead));
            }
            ClaudeWireFrameKind::SystemStatus => {
                if let Some(status) = read_claude_provider_status(&members) {
                    let row = LateAppendableRow::SessionProviderStatusReported(
                        SessionProviderStatusReportedPayload {
                            session_id: session.session_id,
                            run_id: Some(lead.run_id),
                            provider: DESCRIPTOR.provider_id(),
                            status,
                            detail: None,
                            source_epoch: None,
                            source_position: None,
                        },
                    );
                    self.send_row(session, &lead, row, frame_kind).await;
                }
            }
            ClaudeWireFrameKind::SystemWorkerShuttingDown => {
                let marker = RunMarker::WorkerShuttingDown {
                    run_id: lead.run_id,
                    reason: read_claude_worker_shutdown_reason(&members),
                };
                self.send_marker(session, &lead, marker, Some(frame_kind))
                    .await;
            }
            ClaudeWireFrameKind::SystemApiRetry => {
                if members.get("error").and_then(Value::as_str) == Some(CLAUDE_LOGIN_REFUSAL) {
                    session.settle_first_request(ClaudeFirstRequest::LoginRefused);
                }
                let retried = read_claude_api_retry(&members, session.session_id, lead.run_id);
                let row = LateAppendableRow::UsageApiRequestRetried(retried);
                self.send_row(session, &lead, row, frame_kind).await;
                mark_retries_spent(session, members);
            }
            // Claude Code maps its `api_error` onto the retry announcement, which alone is a
            // retried request.
            ClaudeWireFrameKind::SystemApiError => mark_retries_spent(session, members),
            ClaudeWireFrameKind::SystemInformational => {
                if let Some(text) = read_claude_warning(&members) {
                    let notice =
                        SessionNoticePostedPayload::Notice(SessionNotice::ProviderWarning {
                            session_id: session.session_id,
                            source: ProviderWarningSource::Warning,
                            text: Some(text),
                            details: None,
                        });
                    self.send(
                        session,
                        InboundDelivery::SessionNotice {
                            session_id: session.session_id,
                            notice,
                        },
                        Some(frame_kind),
                    )
                    .await;
                }
            }
            ClaudeWireFrameKind::SystemModelRefusalFallback
            | ClaudeWireFrameKind::SystemModelFallback
            | ClaudeWireFrameKind::SystemModelConsentFallback => {
                // Another model took the refused turn, which Claude Code retracts: no refusal.
                if kind == ClaudeWireFrameKind::SystemModelRefusalFallback {
                    session.lock().refusal = None;
                }
                after.running_model = self.reroute(session, &lead, frame_kind, &members).await;
                after.context_read = Some(Some(lead));
            }
            ClaudeWireFrameKind::SystemNotification => {
                if is_claude_goal_check_cap(&members) {
                    session.lock().is_goal_check_capped = true;
                }
            }
            ClaudeWireFrameKind::SystemModelRefusalNoFallback => {
                session.lock().refusal = read_claude_refusal_without_fallback(&members);
            }
            // Claude Code's own reason for the refusal, where it sent one, over its words to the
            // model, which the call's tool result repeats.
            ClaudeWireFrameKind::SystemPermissionDenied => {
                if let (Some(tool_call_id), Some(words)) = (
                    read_non_empty_string(&members, "tool_use_id"),
                    read_non_empty_string(&members, "decision_reason")
                        .or_else(|| read_non_empty_string(&members, "message")),
                ) {
                    session
                        .lock()
                        .failed_call_words
                        .insert(tool_call_id.to_owned(), words.to_owned());
                }
            }
            ClaudeWireFrameKind::StreamEvent => self.stream_event(session, &lead, &frame.text),
            ClaudeWireFrameKind::Assistant => {
                if let Some(mut message) = message {
                    // A login refusal is heard here; an answered request at its `message_start`.
                    if message.error() == Some(CLAUDE_LOGIN_REFUSAL) {
                        session.settle_first_request(ClaudeFirstRequest::LoginRefused);
                    }
                    let usage = frame.observation.message_usage.as_ref();
                    self.assistant(session, &lead, &mut message, usage, &frame.observation.mcp_tool_calls).await;
                }
            }
            ClaudeWireFrameKind::User => {
                if let Some(message) = message {
                    self.user(session, &lead, &message).await;
                }
            }
            // Read above: the session's name, the tasks, a sent message's fate, the quota and the
            // turn's end.
            ClaudeWireFrameKind::SystemSessionTitleChanged
            | ClaudeWireFrameKind::SystemSessionStateChanged
            | ClaudeWireFrameKind::SystemCommandsChanged
            | ClaudeWireFrameKind::SystemTaskStarted
            | ClaudeWireFrameKind::SystemTaskUpdated
            | ClaudeWireFrameKind::SystemTaskProgress
            | ClaudeWireFrameKind::SystemTaskNotification
            | ClaudeWireFrameKind::SystemBackgroundTasksChanged
            | ClaudeWireFrameKind::CommandLifecycle
            | ClaudeWireFrameKind::RateLimitEvent
            | ClaudeWireFrameKind::ResultSuccess
            | ClaudeWireFrameKind::ResultErrorMaxTurns
            | ClaudeWireFrameKind::ResultErrorMaxBudgetUsd
            | ClaudeWireFrameKind::ResultErrorDuringExecution
            | ClaudeWireFrameKind::ResultErrorMaxStructuredOutputRetries
            | ClaudeWireFrameKind::ResultUnlisted { .. }
            // Kinds that add no row; each variant says why.
            | ClaudeWireFrameKind::SystemThinkingTokens
            | ClaudeWireFrameKind::SystemPluginInstall
            | ClaudeWireFrameKind::SystemHookStarted
            | ClaudeWireFrameKind::SystemHookProgress
            | ClaudeWireFrameKind::SystemHookResponse
            | ClaudeWireFrameKind::SystemFilesPersisted
            | ClaudeWireFrameKind::SystemToolUseSummary
            | ClaudeWireFrameKind::SystemMemoryRecall
            | ClaudeWireFrameKind::SystemLocalCommandOutput
            // Control traffic takes the request path or settles a call, never this reader.
            | ClaudeWireFrameKind::ControlRequestCanUseTool
            | ClaudeWireFrameKind::ControlRequestElicitation
            | ClaudeWireFrameKind::ControlRequestRequestUserDialog
            | ClaudeWireFrameKind::ControlRequestHookCallback
            | ClaudeWireFrameKind::ControlRequestMcpMessage
            | ClaudeWireFrameKind::ControlRequestMcpSetServers
            | ClaudeWireFrameKind::ControlRequestInterrupt
            | ClaudeWireFrameKind::ControlRequestSetPermissionMode
            | ClaudeWireFrameKind::ControlRequestSetModel
            | ClaudeWireFrameKind::ControlRequestGetUsage
            | ClaudeWireFrameKind::ControlRequestGetContextUsage
            | ClaudeWireFrameKind::ControlRequestGetSessionCost
            | ClaudeWireFrameKind::ControlRequestListModels
            | ClaudeWireFrameKind::ControlRequestGetBinaryVersion
            | ClaudeWireFrameKind::ControlRequestApplyFlagSettings
            | ClaudeWireFrameKind::ControlRequestRewindFiles
            | ClaudeWireFrameKind::ControlResponseSuccess
            | ClaudeWireFrameKind::ControlResponseError => {}
        }
        after
    }

    // The lead's or a helper's frame closes the windows and notes of the calls it settles: each
    // tool result in a `user` message, and a refusal before the call ran, which nothing ran under.
    fn close_command_windows(
        &self,
        session: &ClaudeSessionStream,
        kind: &ClaudeWireFrameKind,
        body: &ClaudeFrameBody,
    ) {
        let windows = &self.dependencies.command_windows;
        let closing: Vec<_> = match (kind, body) {
            (ClaudeWireFrameKind::User, ClaudeFrameBody::Message(message)) => message
                .tool_results()
                .filter_map(|(tool_use_id, is_error)| {
                    windows.take_tool_result(session.session_id, tool_use_id, is_error)
                })
                .collect(),
            (ClaudeWireFrameKind::SystemPermissionDenied, ClaudeFrameBody::Members(members)) => {
                read_non_empty_string(members, "tool_use_id")
                    .and_then(|tool_use_id| windows.take_unrun(session.session_id, tool_use_id))
                    .into_iter()
                    .collect()
            }
            _ => Vec::new(),
        };
        for closing in closing {
            windows.close(closing);
        }
    }

    /// Sends the pieces and held rows whose time has come at `now`, as the session's timer fires.
    pub(crate) async fn deliver_due(&self, session: &ClaudeSessionStream, now: Instant) {
        let (pieces, released, turn) = {
            let mut readings = session.lock();
            (
                readings.streamed_blocks.due(now),
                readings.buffer.flush_expired(now),
                readings.turn.clone(),
            )
        };
        self.send_rows(session, released, None).await;
        if let Some(turn) = turn {
            self.send_pieces(session, &turn.binding_id, pieces).await;
        }
    }

    /// Releases what the session streamed and buffered, as its process `process` is gone, and
    /// forgets that process's readings; the exit path ends the run its turn was on, but for a run
    /// whose turn did not fit the window, which ends here with its kept failure, saying the
    /// conversation still holds the turn. Answers the tool-server calls the lead and its helpers
    /// still hold, an undo's stop under way among them, each by its task, which the caller settles.
    pub(crate) async fn end_session(
        &self,
        session: &ClaudeSessionStream,
        process: ProviderProcessIdentity,
    ) -> ClaudeExitHolds {
        // The cut can no longer answer, so the failure is handed back now, its run then no longer
        // bound for the exit to end again.
        let too_long_run = session
            .lock()
            .too_long_run
            .as_ref()
            .map(|too_long| too_long.run_id);
        if let Some(run_id) = too_long_run {
            // Claude Code never answered the cut, its process having ended first.
            let failure = too_long_cut_failure(TooLongTurnCutFailureCause::ProcessEnded, None);
            self.end_too_long_run(session, run_id, Some(failure), Vec::new())
                .await;
        }
        let (pieces, released, turn) = {
            let mut readings = session.lock();
            (
                readings.streamed_blocks.end_all(),
                readings.buffer.flush_all(Instant::now()),
                readings.turn.clone(),
            )
        };
        if let Some(turn) = turn {
            self.send_pieces(session, &turn.binding_id, pieces).await;
        }
        self.send_rows(session, released, None).await;
        self.settle_compaction_at_exit(session).await;
        session
            .file_tool_writes
            .settle_all_unread(session.session_id);
        session.note_lead_turn_end();
        let (held, commands) = {
            let mut readings = session.lock();
            readings.daemon_ended.clear();
            readings.carried_ends.clear();
            readings.too_long_run = None;
            readings.now_steers.clear();
            readings.turn = None;
            let commands = readings.command_tasks.forget();
            let tool_server_calls = readings.tool_server_tasks.take_held();
            let held = ClaudeExitHolds {
                tool_server_calls: tool_server_calls.running,
                ended_during_stop: tool_server_calls.ended,
                helper_calls: readings.helper_tool_calls.take_held(),
            };
            readings.tool_server_tasks.forget();
            (held, commands)
        };
        // The process's commands ended with it.
        if let Some(sets) = self.dependencies.command_output.port() {
            sets.provider_exited(session.session_id, &commands);
        }
        self.dependencies
            .context
            .forget_process(session.session_id, process);
        held
    }

    async fn mark_initialized(
        &self,
        session: &ClaudeSessionStream,
        lead: &ClaudeBoundRun,
        model: Option<&str>,
    ) {
        if !session.lock().initialized_runs.insert(lead.run_id) {
            return;
        }
        let marker = RunMarker::ProviderInitialized {
            run_id: lead.run_id,
            provider: DESCRIPTOR.provider_id(),
            model: model.and_then(|model| FreeFormText::new(model.to_owned()).ok()),
        };
        self.send_marker(session, lead, marker, Some("system/init"))
            .await;
    }

    // A model switch's row; a session-long one answers the model every later process starts on.
    async fn reroute(
        &self,
        session: &ClaudeSessionStream,
        lead: &ClaudeBoundRun,
        frame_kind: &str,
        members: &Map<String, Value>,
    ) -> Option<String> {
        let reroute =
            read_claude_model_reroute(frame_kind, members, session.session_id, lead.run_id)?;
        let running_model = (reroute.scope == ModelRerouteScope::Session)
            .then(|| reroute.to_model.as_str().to_owned());
        let to_model = without_larger_window_mark(reroute.to_model.as_str());
        self.dependencies.pricing.mark_in_use(&[to_model]).await;
        self.send_row(
            session,
            lead,
            LateAppendableRow::AgentTurnRerouted(reroute),
            frame_kind,
        )
        .await;
        running_model
    }

    // The quota windows the account's limits frame reports, recorded on the account the process
    // runs on; a refused record is reported.
    async fn record_quota_windows(
        &self,
        session: &ClaudeSessionStream,
        members: &Map<String, Value>,
    ) {
        let Some(sink) = self.dependencies.usage.port() else {
            return;
        };
        let provider_account_id = session.provider_account_id();
        let windows = read_claude_quota_windows(
            members,
            &self.dependencies.usage_probe_models,
            &provider_account_id,
        );
        if let Err(error) = sink
            .record_quota_windows(DESCRIPTOR.provider_id(), provider_account_id, windows)
            .await
        {
            report_engine_failure(session, "the quota windows", &*error);
        }
    }
}

// A run's binding with no tool call.
fn bound(run: &ClaudeBoundRun) -> DeliveryBinding<'static> {
    DeliveryBinding {
        binding_id: run.binding_id.clone(),
        operation: None,
    }
}

// Why a frame of a turn no daemon run holds is dropped.
const UNHELD_FRAME_REASON: &str = "a frame of a turn no daemon run holds has no binding to be \
                                   attributed on, so it is dropped with this record";

// Reports the first frame of each kind in `reports` the reader has no row for, a frame no daemon
// run holds or a `result` of an unlisted subtype; a kind the build sends every turn would
// otherwise log on every frame.
fn record_unmapped(
    session: &ClaudeSessionStream,
    reports: &Mutex<OnceReportedDiagnostics>,
    frame_kind: &str,
    disposition_reason: &str,
) {
    lock(reports).report(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(session.provider_account_id()),
        kind: DriverDiagnosticKind::UnmappedWireKind,
        raw_wire_type: Some(frame_kind.to_owned()),
        disposition_reason: disposition_reason.to_owned(),
        details: Map::from_iter([(
            "sessionId".to_owned(),
            Value::from(session.session_id.to_string()),
        )]),
    });
}

// Marks the session's retries spent when a retry frame says Claude Code gave up retrying.
fn mark_retries_spent(session: &ClaudeSessionStream, members: Map<String, Value>) {
    if classify_claude_spent_retries(&Value::Object(members)).is_some() {
        session.lock().is_retries_spent = true;
    }
}

fn report_engine_failure(
    session: &ClaudeSessionStream,
    what: &'static str,
    error: &(dyn Error + 'static),
) {
    tracing::warn!(
        session_id = %session.session_id,
        what,
        error,
        "the run engine could not take what a Claude Code session reported"
    );
}

// Whether a `result` ended its turn because the conversation no longer fits the window.
pub(super) fn is_too_long_for_window(members: &Map<String, Value>) -> bool {
    read_non_empty_string(members, "terminal_reason")
        .and_then(|reason| ClaudeTerminalReason::from_str(reason).ok())
        .is_some_and(ClaudeTerminalReason::is_too_long)
}

#[cfg(test)]
pub(crate) mod tests;
