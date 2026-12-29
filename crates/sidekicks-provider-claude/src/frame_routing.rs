//! Each Claude Code frame through its session's routing band, on the reader under the band's lock:
//! the thread router decides whether it projects, the usage accountant meters it, a helper's
//! `task_started` registers its child thread and its terminal report or foreground
//! tool result completes it, and the session thread's own handshake and
//! whole `/` list are tapped. A thread's usage is the sum of its assistant messages, each message's
//! last reading counted once, and a lead turn's `result` confirms the thread's sum: the turn's own
//! `usage` raises it where the messages read short of it. Each change names the message whose
//! request it belongs to and what prices that request; a `result`'s names the turn's last message.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::prior_usage::read_prior_emitted;
use sidekicks_provider::port::usage_sink::UsageSink;
use sidekicks_provider::thread_frame_router::{
    ChildRegistrationResult, ChildSpendAttribution, SubagentLifecycleEmission,
    SubagentLifecycleEventType, ThreadFrameRoute,
};
use sidekicks_provider::usage_delta_accountant::{MeteredUsageDelta, ThreadBaseEstablishment};
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::DESCRIPTOR;
use crate::delivery::mcp_tasks::ClaudeTaskRun;
use crate::event_normalizer::{
    ClaudeHelperOutcome, ClaudeSubagentSignal, classify_claude_frame_family_for_routing,
    normalize_claude_subagent_lifecycle,
};
use crate::handshake_register::{ClaudeHandshakeRegister, ClaudeSettledOutputSpeed};
use crate::session::process::ClaudeStreamFrame;
use crate::session::state::{
    CLAUDE_THREAD_FRAME_ROUTER_CONFIG, ClaudeHelperLaunch, ClaudeHelperTask, ClaudeHelperWait,
    ClaudeRegisteredHelper, ClaudeRoutableFrame, ClaudeSessionRoutingBand,
    ClaudeUsageEstablishment,
};
use crate::session::transport::declarations::{self, ClaudeHelperTaskRuns};

mod command_fork;
mod helper_tasks;
mod usage;

pub(crate) use command_fork::{ClaudeCommandFork, ClaudeForkEnd};
pub(crate) use usage::{
    ClaudeHelperContext, ClaudeThreadUsageTally, MirroredUsage, RequestRow, Response,
    response_cache,
};

/// Both the registration and the run binding share the original frame's wait.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeCallRegistration {
    /// The deadline measured from arrival on the reader.
    pub(crate) deadline: Instant,
    /// The router confirms a timely release. Shedding the held frame closes this sender.
    pub(crate) held: Option<watch::Receiver<bool>>,
}

impl ClaudeCallRegistration {
    fn at(now: Instant) -> Self {
        Self {
            deadline: now + CLAUDE_THREAD_FRAME_ROUTER_CONFIG.pending_registration_timeout,
            held: None,
        }
    }

    /// A registered frame stays valid after its original registration deadline.
    pub(crate) fn was_shed(&self) -> bool {
        self.held.as_ref().is_some_and(|registered| {
            (Instant::now() >= self.deadline || registered.has_changed().is_err())
                && !*registered.borrow()
        })
    }
}

/// What the routing band read off one frame: its route, the helper starts and ends it reports,
/// in order, the usage it and any frame its registration released metered, and the output speed
/// its handshake settled for the armed run.
#[derive(Debug)]
pub(crate) struct ClaudeRoutedObservation {
    /// The router's decision.
    pub(crate) route: ThreadFrameRoute,
    /// Each helper that started or ended, a start ahead of the frame's own rows.
    pub(crate) helper_lifecycle: Vec<SubagentLifecycleEmission>,
    /// Native outcomes confirmed without a task notification.
    pub(crate) confirmed_ends: HashMap<String, ClaudeConfirmedEnd>,
    /// The earlier helper mirror confirmed by this exact block.
    pub(crate) matched: Option<RequestRow>,
    /// This response's observed context, scoped to the registered helper invocation.
    pub(crate) helper_context: Option<ClaudeHelperContext>,
    /// A helper's own progress snapshot, accepted before its route can retire.
    pub(crate) helper_progress: Option<(String, declarations::ClaudeHelperCounts)>,
    /// The single registered helper's original call, when a start resolves earlier frames.
    pub(crate) original_parent: Option<String>,
    /// The registration evidence for the calls on this frame.
    pub(crate) call_registration: ClaudeCallRegistration,
    /// The usage metered, in stream order, for the stream to record on its run.
    pub(crate) metered: Vec<ClaudeMeteredReading>,
    /// The output speed the session thread's handshake settled, for the run engine.
    pub(crate) settled_output_speed: Option<ClaudeSettledOutputSpeed>,
}

/// One invocation confirmed by a foreground result or a terminal update and removal.
#[derive(Debug)]
pub(crate) struct ClaudeConfirmedEnd {
    /// The task invocation whose terminal update was confirmed.
    pub(crate) run: ClaudeTaskRun,
    /// The start's identity, shared with the route independently of delivery lag.
    pub(crate) backgrounded: Arc<OnceLock<()>>,
    /// Frame that confirmed the outcome.
    pub(crate) frame_kind: &'static str,
    /// Claude Code's terminal outcome for this invocation.
    pub(crate) outcome: ClaudeHelperOutcome,
}

/// One frame handed back by the routing band with what it read off it, and each helper frame the
/// frame's start of that helper released from its hold, with what was read off that frame, in
/// arrival order, so the stream reads it as it would have been read unheld.
pub(crate) struct ClaudeRoutedFrames {
    /// The frame.
    pub(crate) frame: ClaudeStreamFrame,
    /// What the band read off it.
    pub(crate) routed: ClaudeRoutedObservation,
    /// The helper frames it released, each routed as its helper's.
    pub(crate) released_helper_frames: Vec<ClaudeReleasedFrame>,
}

/// A forwarded frame released by helper registration, with its original position.
pub(crate) struct ClaudeReleasedFrame {
    /// Number of preceding entries on the same helper's mirror.
    pub(crate) earlier_mirrors: usize,
    /// The original native frame.
    pub(crate) frame: ClaudeStreamFrame,
    /// Routing facts verified at registration.
    pub(crate) routed: ClaudeRoutedObservation,
}

/// One metered change of a thread's usage, by the helper it came from.
#[derive(Debug)]
pub(crate) struct ClaudeMeteredReading {
    /// The helper whose thread spent it, its `agent_id`; `None` for the session's own thread.
    pub(crate) subagent_id: Option<String>,
    /// A result's aggregate surplus, with no identified request.
    pub(crate) is_residual: bool,
    /// The change.
    pub(crate) delta: MeteredUsageDelta,
}

impl ClaudeRoutedObservation {
    /// An observation that cannot change the routing band or any caller's usage.
    pub(crate) fn quarantined(now: Instant) -> Self {
        Self {
            route: ThreadFrameRoute::Quarantined,
            helper_lifecycle: Vec::new(),
            confirmed_ends: HashMap::new(),
            helper_progress: None,
            matched: None,
            helper_context: None,
            original_parent: None,
            call_registration: ClaudeCallRegistration::at(now),
            metered: Vec::new(),
            settled_output_speed: None,
        }
    }
}

/// Routes and meters every session's frames through the routing band each session holds.
pub(crate) struct ClaudeFrameRouting {
    handshakes: Arc<ClaudeHandshakeRegister>,
    usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
}

impl ClaudeFrameRouting {
    /// Routing that taps handshakes into `handshakes` and hands metered usage to `usage` once it
    /// is registered.
    pub(crate) fn new(
        handshakes: Arc<ClaudeHandshakeRegister>,
        usage: Arc<PortRegistration<Arc<dyn UsageSink>>>,
    ) -> Self {
        Self { handshakes, usage }
    }

    /// Binds a session's own thread into `band`: its base registers first, since a released usage
    /// frame meters at once and an unestablished thread refuses it, then the frames held for it
    /// routed again. A resumed thread's base is the daemon's prior-emitted sum; one that cannot be
    /// read is recorded and starts at zero, since failing here would orphan a live process.
    pub(crate) async fn bind_session_thread(
        &self,
        band: &mut ClaudeSessionRoutingBand,
        session_id: SessionId,
        provider_session_id: &str,
        establishment: &ClaudeUsageEstablishment,
    ) {
        let base = match establishment {
            ClaudeUsageEstablishment::Fresh => ThreadBaseEstablishment::Fresh,
            ClaudeUsageEstablishment::Resume {
                prior_emitted_thread_id,
            } => ThreadBaseEstablishment::Resume {
                prior_emitted_cumulative: read_prior_emitted(
                    &self.usage,
                    DESCRIPTOR.provider_id(),
                    session_id,
                    prior_emitted_thread_id,
                )
                .await,
            },
        };
        bind_thread(band, provider_session_id, base);
    }

    /// Routes one `frame` of `session_id`'s process and hands it back with what the band read off
    /// it and the helper frames it released, as [`route_in_band`] does, once the session thread's
    /// own handshake is tapped.
    pub(crate) fn route_frame(
        &self,
        band: &mut ClaudeSessionRoutingBand,
        session_id: SessionId,
        provider_session_id: &str,
        frame: ClaudeStreamFrame,
    ) -> ClaudeRoutedFrames {
        let observation = &frame.observation;
        let mut settled_output_speed = None;
        // Only the session's own thread counts; a helper's handshake says nothing about the
        // session's process.
        if observation.subagent_id.is_none()
            && let Some(handshake) = &observation.handshake
        {
            settled_output_speed = self.handshakes.observe_handshake_declaration(
                session_id,
                provider_session_id,
                handshake.clone(),
            );
        }
        let mut routed = route_in_band(band, session_id, provider_session_id, frame);
        routed.routed.settled_output_speed = settled_output_speed;
        routed
    }

    // Registers a started helper's child thread at a zero usage base and reports its start once,
    // answering the helper's frames its registration released; a repeat announcement is recorded
    // and starts nothing.
    fn register_helper(
        band: &mut ClaudeSessionRoutingBand,
        session_id: SessionId,
        provider_session_id: &str,
        frame: &mut ClaudeStreamFrame,
        routed: &mut ClaudeRoutedObservation,
    ) -> Vec<ClaudeReleasedFrame> {
        let observation = &mut frame.observation;
        let Some(start) = &mut observation.subagent_lifecycle else {
            return Vec::new();
        };
        let id = &start.subagent_id;
        if id == provider_session_id {
            return Vec::new();
        }
        let known = band.helper_tasks.get(id);
        if !start.is_declared_helper && known.is_none() {
            return Vec::new();
        }
        let run_id = match &observation.helper_task_runs {
            Some(ClaudeHelperTaskRuns::Event { run_id, .. }) => run_id.as_deref(),
            Some(ClaudeHelperTaskRuns::Listed(_)) | None => None,
        };
        let registered = known.and_then(|task| task.registered.as_ref());
        let is_active = band.accountant.has_thread(id);
        if let Some(task) = known
            && let Some(prior) = registered
            && ((prior.run == task.latest && (run_id.is_some() || is_active))
                || (is_active && !prior.run.is_numbered())
                || (matches!(prior.launch, ClaudeHelperLaunch::Command)
                    && run_id.is_none()
                    && (start.parent_tool_use_id.is_none()
                        || start.parent_tool_use_id == prior.current_call)))
        {
            // A replay after completion must not reopen the run or its foreground wait.
            report(
                session_id,
                DriverDiagnosticKind::ThreadDuplicateChildAnnouncement,
                Some(&observation.frame_kind),
                "a repeated helper start keeps the original registration",
                [("childThreadId", Value::from(id.clone()))],
            );
            return Vec::new();
        }
        let launcher = start
            .parent_task_id
            .clone()
            .unwrap_or_else(|| provider_session_id.to_owned());
        let command_member = observation.subagent_id.is_none()
            && band.is_fork_start(start, &frame.text, provider_session_id, registered);
        let command_root = command_member && start.parent_task_id.is_none();
        let normalized = normalize_claude_subagent_lifecycle(
            start,
            provider_session_id,
            registered.is_some() || command_root,
            |id| band.router.child_attribution_for(id).is_some(),
        );
        let Some(mut announcement) = normalized.announcement else {
            return Vec::new();
        };
        if announcement
            .waiting_call_id
            .as_ref()
            .is_some_and(|call_id| band.message_call_ids.contains(call_id))
        {
            announcement.waiting_call_id = None;
        }
        // A newer start can beat the previous run's notification. Complete its live openings
        // before admitting the replacement. A foreground result may have done this already.
        if band
            .router
            .child_attribution_for(&normalized.subagent_id)
            .is_some()
        {
            let prior_call = band
                .router
                .call_awaiting_child(&normalized.subagent_id)
                .map(str::to_owned);
            complete_helper(band, &normalized.subagent_id, prior_call, routed);
        }
        let ChildRegistrationResult::Registered {
            child_thread_id,
            released_frames,
            ..
        } = band.router.register_child_thread(announcement)
        else {
            return Vec::new();
        };
        let task = band
            .helper_tasks
            .entry(child_thread_id.clone())
            .or_insert_with(|| ClaudeHelperTask {
                latest: ClaudeTaskRun::new(run_id),
                ..ClaudeHelperTask::default()
            });
        // An unnumbered resume can inherit a newer list entry, never an ended run's number.
        let run = if run_id.is_none()
            && task
                .registered
                .as_ref()
                .is_some_and(|prior| prior.run == task.latest)
        {
            ClaudeTaskRun::default()
        } else {
            task.latest.clone()
        };
        // A resume names the new call on the task but keeps the first parent on messages.
        let resumed = task.registered.is_some();
        // The list can precede the start, including a new run of a known helper.
        // An unnumbered resume cannot inherit the previous run's membership.
        if start.is_backgrounded == Some(true) {
            task.background = Some(run.clone());
        } else if (resumed && !run.is_numbered()) || task.background.as_ref() != Some(&run) {
            task.background = None;
        }
        let launch = match task.registered.take() {
            Some(previous) => {
                start.prior_outcome = previous.terminal;
                previous.launch
            }
            None if command_root => ClaudeHelperLaunch::Command,
            None => ClaudeHelperLaunch::Agent(
                normalized
                    .parent_tool_use_id
                    .clone()
                    .filter(|id| !band.message_call_ids.contains(id)),
            ),
        };
        // Only an accepted start gets a new event. The reader sees replacements
        // before the delivery task can retire their previous child routes.
        let backgrounded = Arc::default();
        if command_member {
            band.command_fork
                .get_or_insert_with(ClaudeCommandFork::default)
                .register(id, &backgrounded, command_root && !resumed);
        }
        start.backgrounded = Some(Arc::clone(&backgrounded));
        task.registered = Some(ClaudeRegisteredHelper {
            wait: ClaudeHelperWait::None,
            backgrounded,
            resumed,
            final_text: false,
            counts: None,
            current_call: normalized.parent_tool_use_id.clone(),
            launch: launch.clone(),
            launcher,
            run,
            background_removed: false,
            terminal: None,
        });
        if let ClaudeHelperLaunch::Agent(Some(parent)) = launch
            && band.helper_started_by(&parent) == Some(child_thread_id.as_str())
        {
            routed.original_parent = Some(parent);
        }
        band.accountant
            .establish_thread(child_thread_id, ThreadBaseEstablishment::Fresh);
        routed.helper_lifecycle.push(SubagentLifecycleEmission {
            event_type: SubagentLifecycleEventType::Started,
            subagent_id: normalized.subagent_id,
            parent_tool_call_id: normalized.parent_tool_use_id,
        });
        Self::route_released(band, provider_session_id, released_frames)
    }

    // A helper's released frames follow its start with their own readings attached.
    // Only session registration has no queued frame to carry what it metered.
    fn route_released(
        band: &mut ClaudeSessionRoutingBand,
        provider_session_id: &str,
        released: Vec<ClaudeRoutableFrame>,
    ) -> Vec<ClaudeReleasedFrame> {
        let mut helper_frames = Vec::new();
        for mut frame in released {
            if !band.accepts_fork_row(provider_session_id, &mut frame.frame) {
                continue;
            }
            // A helper can resume while a notification waits for its sender's registration.
            if matches!(
                &frame.frame.observation.helper_task_runs,
                Some(ClaudeHelperTaskRuns::Event { .. })
            ) && !helper_tasks::accept(band, &frame.frame.observation)
            {
                continue;
            }
            let now = Instant::now();
            let route = band.router.route_frame(&frame, now);
            if let Some((deadline, registered)) = frame.call_registration.take() {
                if now < deadline && matches!(route, ThreadFrameRoute::ChildTranscript { .. }) {
                    if let Some(opening) = &frame.frame.callback {
                        opening.register_helper(band, &frame.frame.observation);
                    }
                    registered.send_replace(true);
                } else {
                    // A late announcement cannot reopen the expired call on replay.
                    frame.frame.observation.mcp_tool_calls.clear();
                }
            }
            let mut released_routed = ClaudeRoutedObservation::quarantined(now);
            apply_route(band, &frame, &route, &mut released_routed);
            if matches!(route, ThreadFrameRoute::ChildTranscript { .. }) {
                released_routed.route = route;
                helper_frames.push(ClaudeReleasedFrame {
                    earlier_mirrors: frame.earlier_mirrors,
                    frame: frame.frame,
                    routed: released_routed,
                });
            } else {
                band.usage_tally.unrouted.extend(released_routed.metered);
            }
        }
        helper_frames
    }
}

/// Binds `provider_session_id`'s own thread into `band` at `base`: its base registers first, since
/// a released usage frame meters at once and an unestablished thread refuses it, then the frames
/// held for it routed again, as its own, so none is a helper's.
pub(crate) fn bind_thread(
    band: &mut ClaudeSessionRoutingBand,
    provider_session_id: &str,
    base: ThreadBaseEstablishment,
) {
    band.accountant
        .establish_thread(provider_session_id.to_owned(), base);
    let released = band
        .router
        .register_session_thread(provider_session_id.to_owned());
    ClaudeFrameRouting::route_released(band, provider_session_id, released);
}

/// Routes one `frame` of `session_id`'s process through `band` alone, whose session thread is
/// `provider_session_id`, and hands it back with what the band read off it and the helper frames
/// it released. A helper's start registers its child before the frame routes, or the frame would
/// be held for its own registration; a helper's end completes it after, so the end is still kept
/// out of the session's transcript.
pub(crate) fn route_in_band(
    band: &mut ClaudeSessionRoutingBand,
    session_id: SessionId,
    provider_session_id: &str,
    mut frame: ClaudeStreamFrame,
) -> ClaudeRoutedFrames {
    let observation = &mut frame.observation;
    let now = Instant::now();
    let mut released_helper_frames = Vec::new();
    let mut routed = ClaudeRoutedObservation::quarantined(now);
    routed.metered = std::mem::take(&mut band.usage_tally.unrouted);
    if observation.subagent_id.as_deref() == Some(provider_session_id)
        && !observation.unresolved_parent
    {
        // A helper id that collides with the session cannot authorize lead output.
        return ClaudeRoutedFrames {
            frame,
            routed,
            released_helper_frames,
        };
    }
    if observation.unresolved_parent {
        let Some(child) = observation
            .subagent_id
            .as_deref()
            .and_then(|id| band.helper_started_by(id))
        else {
            // A parent call is never itself a thread id, even if their wire values coincide.
            return ClaudeRoutedFrames {
                frame,
                routed,
                released_helper_frames,
            };
        };
        observation.subagent_id = Some(child.to_owned());
        observation.unresolved_parent = false;
    }
    // An older run cannot complete the live thread, move it to the background or reach the
    // delivery task that closes the helper's run, calls and controls.
    if !helper_tasks::accept(band, observation) {
        observation.subagent_lifecycle = None;
        observation.backgrounded_helper_id = None;
        return ClaudeRoutedFrames {
            frame,
            routed,
            released_helper_frames,
        };
    }
    // A helper a `SendMessage` call wakes runs on past the call's result, whether its start
    // came before the call or comes after it.
    for call_id in &observation.message_call_ids {
        let waiting_helper_id = band
            .router
            .child_waiting_on_call(call_id)
            .map(str::to_owned);
        if let Some(helper_id) = waiting_helper_id {
            band.router.stop_waiting_on_child(&helper_id);
        }
        band.message_call_ids.insert(call_id.clone());
    }
    // A start naming a call answered earlier in the turn waits on nothing, so the ids are kept
    // until the lead's turn ends.
    if observation.subagent_id.is_none() && observation.frame_kind == "result" {
        band.message_call_ids.clear();
    }
    if let Some(signal) = &observation.subagent_lifecycle
        && signal.signal == ClaudeSubagentSignal::SubagentStart
    {
        released_helper_frames = ClaudeFrameRouting::register_helper(
            band,
            session_id,
            provider_session_id,
            &mut frame,
            &mut routed,
        );
    }
    let observation = &frame.observation;
    // A helper moved to the background runs on past its call's result.
    if let Some(helper_id) = &observation.backgrounded_helper_id {
        band.router.stop_waiting_on_child(helper_id);
    }
    let call_registration = if !observation.mcp_tool_calls.is_empty()
        && let Some(helper) = &observation.subagent_id
        && band.router.child_attribution_for(helper).is_none()
    {
        let (sender, held) = watch::channel(false);
        routed.call_registration.held = Some(held);
        Some((routed.call_registration.deadline, sender))
    } else {
        None
    };
    let frame = ClaudeRoutableFrame {
        earlier_mirrors: observation
            .subagent_id
            .as_deref()
            .map_or(0, |id| band.earlier_mirrors(id)),
        call_registration,
        // Claude Code's frames carry no thread id: a helper's own id, else the session's.
        thread_id: observation
            .subagent_id
            .clone()
            .unwrap_or_else(|| provider_session_id.to_owned()),
        family_class: classify_claude_frame_family_for_routing(
            &observation.frame_kind,
            observation.cumulative_usage.is_some(),
        ),
        frame,
    };
    let route = band.router.route_frame(&frame, now);
    apply_route(band, &frame, &route, &mut routed);
    routed.route = route;
    ClaudeRoutedFrames {
        frame: frame.frame,
        routed,
        released_helper_frames,
    }
}

// Meter usage on the originating thread before any rows are delivered. Display-only
// task counters never enter that accountant.
fn apply_route(
    band: &mut ClaudeSessionRoutingBand,
    frame: &ClaudeRoutableFrame,
    route: &ThreadFrameRoute,
    routed: &mut ClaudeRoutedObservation,
) {
    match route {
        ThreadFrameRoute::Project
        | ThreadFrameRoute::RouteConnectionScoped
        | ThreadFrameRoute::CarveOutUsage { .. }
        | ThreadFrameRoute::ChildTranscript { .. } => {
            routed.metered.extend(band.meter(
                frame,
                &mut routed.helper_context,
                &mut routed.matched,
            ));
            routed.helper_progress = helper_tasks::progress(band, frame);
            complete_ended_helpers(band, frame, routed);
        }
        // The router records a held or quarantined frame itself; an ask travels as a request.
        ThreadFrameRoute::CarveOutInteractiveRequest { .. }
        | ThreadFrameRoute::HeldPendingRegistration
        | ThreadFrameRoute::Quarantined => {}
    }
}

// A notification ends the helper. A confirmed background removal or an answer
// to a blocking foreground call can also end it if that notification is lost.
fn complete_ended_helpers(
    band: &mut ClaudeSessionRoutingBand,
    frame: &ClaudeRoutableFrame,
    routed: &mut ClaudeRoutedObservation,
) {
    let observation = &frame.frame.observation;
    if let Some(report) = &observation.helper_task_runs {
        helper_tasks::observe_ends(band, report, routed);
    }
    if let Some(signal) = &observation.subagent_lifecycle
        && signal.signal == ClaudeSubagentSignal::SubagentStop
    {
        if let Some(start) = band
            .helper_tasks
            .get_mut(&signal.subagent_id)
            .and_then(|task| task.registered.as_mut())
        {
            start.wait = ClaudeHelperWait::None;
        }
        complete_helper(
            band,
            &signal.subagent_id,
            signal.parent_tool_use_id.clone(),
            routed,
        );
    }
    if observation.answered_call_ids.is_empty() {
        return;
    }
    // Only the parent that issued this call can end its child by answering it.
    for call_id in &observation.answered_call_ids {
        if let Some(helper_id) = band.helper_started_by(call_id).map(str::to_owned)
            && band.router.child_waiting_on_call(call_id) == Some(helper_id.as_str())
            && let Some(start) = band
                .helper_tasks
                .get_mut(&helper_id)
                .and_then(|task| task.registered.as_mut())
            && start.launcher == frame.thread_id
            && start.wait != ClaudeHelperWait::Replay
            && !start.resumed
            && start.current_call.as_ref() == Some(call_id)
        {
            // A bundled answer can release a known terminal status. Only a
            // structured result matching this launch can supply a missing status.
            if observation.completed_helper_id.is_some() {
                if !start.matches_result(&helper_id, frame) {
                    continue;
                }
                start.terminal.get_or_insert(ClaudeHelperOutcome::Completed);
            }
            if let Some(end) = start.confirmed_end("user") {
                routed.confirmed_ends.insert(helper_id.clone(), end);
            } else {
                start.wait = ClaudeHelperWait::Outcome;
            }
            complete_helper(band, &helper_id, Some(call_id.clone()), routed);
        }
    }
}

impl ClaudeSessionRoutingBand {
    /// A removal belongs only to the invocation whose task disappeared.
    pub(crate) fn finish_removed_helper(
        &mut self,
        id: &str,
        end: &ClaudeConfirmedEnd,
    ) -> Option<SubagentLifecycleEmission> {
        let start = self.helper_tasks.get_mut(id)?.registered.as_mut()?;
        if start.wait != ClaudeHelperWait::Replay
            || !Arc::ptr_eq(&start.backgrounded, &end.backgrounded)
        {
            return None;
        }
        start.wait = ClaudeHelperWait::None;
        let call = start.current_call.clone();
        retire_helper(self, id, call)
    }
}

// Completes a helper's child thread and reports its end once, for a helper the router held.
fn complete_helper(
    band: &mut ClaudeSessionRoutingBand,
    helper_id: &str,
    parent_tool_call_id: Option<String>,
    routed: &mut ClaudeRoutedObservation,
) {
    routed
        .helper_lifecycle
        .extend(retire_helper(band, helper_id, parent_tool_call_id));
}

fn retire_helper(
    band: &mut ClaudeSessionRoutingBand,
    helper_id: &str,
    parent_tool_call_id: Option<String>,
) -> Option<SubagentLifecycleEmission> {
    let attribution = band.router.child_attribution_for(helper_id).cloned();
    if !band.router.complete_child_thread(helper_id) {
        return None;
    }
    band.accountant.release_thread(helper_id);
    band.usage_tally.release(helper_id);
    if let Some(ChildSpendAttribution::Subagent { subagent_id }) = attribution {
        Some(SubagentLifecycleEmission {
            event_type: SubagentLifecycleEventType::Completed,
            subagent_id,
            parent_tool_call_id,
        })
    } else {
        None
    }
}

fn report<const FIELDS: usize>(
    session_id: SessionId,
    kind: DriverDiagnosticKind,
    raw_wire_type: Option<&str>,
    disposition_reason: &str,
    details: [(&str, Value); FIELDS],
) {
    let mut fields = Map::from_iter(
        details
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value)),
    );
    fields.insert("sessionId".to_owned(), Value::from(session_id.to_string()));
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: None,
        kind,
        raw_wire_type: raw_wire_type.map(str::to_owned),
        disposition_reason: disposition_reason.to_owned(),
        details: fields,
    });
}
