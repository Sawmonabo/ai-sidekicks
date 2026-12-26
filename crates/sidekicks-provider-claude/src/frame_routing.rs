//! Each Claude Code frame through its session's routing band, on the reader under the band's lock:
//! the thread router decides whether it projects, the usage accountant meters it, a helper's
//! `task_started` registers its child thread and its `task_notification`, or for a foreground
//! helper its helper-tool call's result, completes it, and the session thread's own handshake and
//! whole `/` list are tapped. A thread's usage is the sum of its assistant messages, each message's
//! last reading counted once, and a lead turn's `result` confirms the thread's sum: the turn's own
//! `usage` raises it where the messages read short of it. Each change names the message whose
//! request it belongs to and what prices that request; a `result`'s names the turn's last message.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::prior_usage::read_prior_emitted;
use sidekicks_provider::port::usage_sink::UsageSink;
use sidekicks_provider::thread_frame_router::{
    ChildRegistrationResult, ChildSpendAttribution, SubagentLifecycleEmission,
    SubagentLifecycleEventType, ThreadFrameRoute,
};
use sidekicks_provider::usage_delta_accountant::{
    CumulativeUsageReading, MeteredUsageDelta, ThreadBaseEstablishment, UsageAxisCounts,
    UsageRequestFacts, combine_count,
};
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
    CLAUDE_THREAD_FRAME_ROUTER_CONFIG, ClaudeHelperTask, ClaudeRegisteredHelper,
    ClaudeRoutableFrame, ClaudeSessionRoutingBand, ClaudeUsageEstablishment,
};
use crate::session::transport::declarations::{
    self, ClaudeHelperTaskRuns, ClaudeMessageRequestFacts, ClaudeMessageUsageObservation,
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
    /// The single registered helper's original call, when a start resolves earlier frames.
    pub(crate) original_parent: Option<String>,
    /// The registration evidence for the calls on this frame.
    pub(crate) call_registration: ClaudeCallRegistration,
    /// The usage metered, in stream order, for the stream to record on its run.
    pub(crate) metered: Vec<ClaudeMeteredReading>,
    /// The output speed the session thread's handshake settled, for the run engine.
    pub(crate) settled_output_speed: Option<ClaudeSettledOutputSpeed>,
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
    pub(crate) released_helper_frames: Vec<(ClaudeStreamFrame, ClaudeRoutedObservation)>,
}

/// One metered change of a thread's usage, by the helper it came from.
#[derive(Debug)]
pub(crate) struct ClaudeMeteredReading {
    /// The helper whose thread spent it, its `agent_id`; `None` for the session's own thread.
    pub(crate) subagent_id: Option<String>,
    /// The change.
    pub(crate) delta: MeteredUsageDelta,
}

/// Each thread's usage as its messages sum it, held in a session's routing band beside the
/// accountant, and the readings metered off frames no route was waiting on.
#[derive(Debug, Default)]
pub(crate) struct ClaudeThreadUsageTally {
    threads: HashMap<String, ClaudeThreadMessages>,
    unrouted: Vec<ClaudeMeteredReading>,
}

// One thread's sum: the messages before the open one, the open one, and the sum as the thread's
// last `result` confirmed it.
#[derive(Debug)]
struct ClaudeThreadMessages {
    finished: UsageAxisCounts,
    open: Option<ClaudeMessageUsageObservation>,
    confirmed: UsageAxisCounts,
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
    /// own handshake and command list are tapped.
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
        if observation.subagent_id.is_none() {
            if let Some(commands) = &observation.commands_changed {
                self.handshakes
                    .replace_commands(session_id, provider_session_id, commands);
            }
            if let Some(handshake) = &observation.handshake {
                settled_output_speed = self.handshakes.observe_handshake_declaration(
                    session_id,
                    provider_session_id,
                    handshake.clone(),
                );
            }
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
        observation: &mut declarations::ClaudeInboundFrameObservation,
        routed: &mut ClaudeRoutedObservation,
    ) -> Vec<(ClaudeStreamFrame, ClaudeRoutedObservation)> {
        let Some(start) = &mut observation.subagent_lifecycle else {
            return Vec::new();
        };
        let signal = start.clone();
        let id = &signal.subagent_id;
        let known = band.helper_tasks.get(id);
        if !signal.is_declared_helper && known.is_none() {
            return Vec::new();
        }
        let run_id = match &observation.helper_task_runs {
            Some(ClaudeHelperTaskRuns::Event { run_id, .. }) => run_id.as_deref(),
            Some(ClaudeHelperTaskRuns::Listed(_)) | None => None,
        };
        let registered = known.and_then(|task| task.registered.as_ref());
        let is_active = band.accountant.has_thread(id);
        if let Some(task) = known
            && let Some(start) = registered
            && ((start.run == task.latest && (run_id.is_some() || is_active))
                || (is_active && !start.run.is_numbered()))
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
        let launcher = signal
            .parent_task_id
            .clone()
            .unwrap_or_else(|| provider_session_id.to_owned());
        let normalized = normalize_claude_subagent_lifecycle(
            signal,
            provider_session_id,
            registered.is_some(),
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
                registered: None,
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
        let original_parent = match task.registered.take() {
            Some(previous) => {
                start.prior_outcome = previous.terminal;
                previous.original_parent
            }
            None => normalized
                .parent_tool_use_id
                .clone()
                .filter(|id| !band.message_call_ids.contains(id)),
        };
        // Only an accepted start gets a new event. The reader sees replacements
        // before the delivery task can retire their previous child routes.
        let backgrounded = Arc::default();
        start.backgrounded = Some(Arc::clone(&backgrounded));
        task.registered = Some(ClaudeRegisteredHelper {
            backgrounded,
            original_parent: original_parent.clone(),
            launcher,
            run,
            terminal: None,
        });
        if let Some(parent) = original_parent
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
        Self::route_released(band, released_frames)
    }

    // Routes again each frame a registration released, answering each that routes as a helper's
    // own with what was read off it; what it metered waits for the next frame's routing to carry
    // it.
    fn route_released(
        band: &mut ClaudeSessionRoutingBand,
        released: Vec<ClaudeRoutableFrame>,
    ) -> Vec<(ClaudeStreamFrame, ClaudeRoutedObservation)> {
        let mut helper_frames = Vec::new();
        for mut frame in released {
            // A helper can resume while a notification waits for its sender's registration.
            if matches!(
                &frame.frame.observation.helper_task_runs,
                Some(ClaudeHelperTaskRuns::Event { .. })
            ) && !accept_helper_runs(band, &frame.frame.observation)
            {
                continue;
            }
            let now = Instant::now();
            let route = band.router.route_frame(&frame, now);
            if let Some((deadline, registered)) = frame.call_registration.take() {
                if now < deadline && matches!(route, ThreadFrameRoute::ChildTranscript { .. }) {
                    registered.send_replace(true);
                } else {
                    // A late announcement cannot reopen the expired call on replay.
                    frame.frame.observation.mcp_tool_calls.clear();
                }
            }
            let mut released_routed = ClaudeRoutedObservation {
                route: ThreadFrameRoute::Quarantined,
                helper_lifecycle: Vec::new(),
                original_parent: None,
                call_registration: ClaudeCallRegistration::at(now),
                metered: Vec::new(),
                settled_output_speed: None,
            };
            apply_route(band, &frame, &route, &mut released_routed);
            band.usage_tally
                .unrouted
                .extend(std::mem::take(&mut released_routed.metered));
            if matches!(route, ThreadFrameRoute::ChildTranscript { .. }) {
                released_routed.route = route;
                helper_frames.push((frame.frame, released_routed));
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
    ClaudeFrameRouting::route_released(band, released);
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
    let mut routed = ClaudeRoutedObservation {
        route: ThreadFrameRoute::Quarantined,
        helper_lifecycle: Vec::new(),
        original_parent: None,
        call_registration: ClaudeCallRegistration::at(now),
        metered: std::mem::take(&mut band.usage_tally.unrouted),
        settled_output_speed: None,
    };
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
    if !accept_helper_runs(band, observation) {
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
            observation,
            &mut routed,
        );
    }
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

// The latest list supplies evidence for starts that have not arrived yet. A listed task gets
// no route. Its evidence expires at the first list that omits it unless a start registered it.
fn accept_helper_runs(
    band: &mut ClaudeSessionRoutingBand,
    observation: &declarations::ClaudeInboundFrameObservation,
) -> bool {
    match &observation.helper_task_runs {
        Some(ClaudeHelperTaskRuns::Event {
            task_id,
            run_id,
            terminal,
        }) => {
            let Some(task) = band.helper_tasks.get_mut(task_id) else {
                return true;
            };
            // A replacement can be listed before it starts. A numbered terminal report
            // still belongs to the original invocation while its registration is current.
            let is_ending =
                terminal.is_some() || observation.frame_kind == "system/task_notification";
            if let Some(id) = run_id
                && !(is_ending
                    && task
                        .registered
                        .as_ref()
                        .is_some_and(|start| start.run.matches(id)))
            {
                let is_active = band.router.child_attribution_for(task_id).is_some();
                if !task.observe_run(id, is_active || is_ending) {
                    return false;
                }
                // An update from a future run cannot move or end the previous registration.
                if observation.frame_kind != "system/task_started"
                    && task
                        .registered
                        .as_ref()
                        .is_some_and(|start| start.run != task.latest)
                {
                    return false;
                }
            }
            if let (Some(status), Some(start)) = (terminal, &mut task.registered) {
                start.terminal = Some(*status);
            }
            true
        }
        Some(ClaudeHelperTaskRuns::Listed(entries)) => {
            let listed: HashSet<_> = entries.iter().map(|(id, _)| id.as_str()).collect();
            band.helper_tasks
                .retain(|id, task| task.registered.is_some() || listed.contains(id.as_str()));
            for (task_id, run_id) in entries {
                let task = band.helper_tasks.entry(task_id.clone()).or_default();
                if let Some(run_id) = run_id {
                    task.observe_run(run_id, band.router.child_attribution_for(task_id).is_some());
                }
            }
            true
        }
        None => true,
    }
}

impl ClaudeHelperTask {
    // The first numbered report can identify a start whose own run id was omitted.
    fn observe_run(&mut self, run_id: &str, can_identify_start: bool) -> bool {
        let order = self.latest.observe(run_id);
        if order.is_lt() {
            return false;
        }
        if can_identify_start
            && let Some(registered) = &mut self.registered
            && !registered.run.is_numbered()
        {
            // The previous run's last id can be replayed after an unnumbered resume.
            if order.is_eq() {
                return false;
            }
            registered.run = self.latest.clone();
        }
        true
    }
}

impl ClaudeMessageUsageObservation {
    /// Raises this message to its `later` reading: the larger counts, cache write and searches,
    /// every other fact as `later` reads it.
    pub(crate) fn raise(&mut self, later: &ClaudeMessageUsageObservation) {
        let (so_far, read) = (&self.request, &later.request);
        let larger = |so_far, read| combine_count(so_far, read, u64::max);
        self.counts = self.counts.larger(later.counts);
        self.request = ClaudeMessageRequestFacts {
            cache_write_extended_tokens: larger(
                so_far.cache_write_extended_tokens,
                read.cache_write_extended_tokens,
            ),
            web_search_requests: larger(so_far.web_search_requests, read.web_search_requests),
            ..read.clone()
        };
    }

    /// What prices this message's whole request, its whole cache write and searches included.
    pub(crate) fn whole_request(&self) -> UsageRequestFacts {
        UsageRequestFacts {
            cache_write_extended_tokens: self.request.cache_write_extended_tokens,
            web_search_requests: self.request.web_search_requests,
            ..request_selectors(&self.message_id, &self.request)
        }
    }
}

impl ClaudeThreadMessages {
    // A thread whose sum starts at `base`, the accountant's base for it.
    fn starting_at(base: UsageAxisCounts) -> Self {
        Self {
            finished: base,
            open: None,
            confirmed: base,
        }
    }

    fn total(&self) -> UsageAxisCounts {
        self.open
            .as_ref()
            .map_or(self.finished, |open| self.finished.added(open.counts))
    }

    // A message's reading, with the thread's sum and what prices the change: the same message's
    // counts only grow, and another message closes the one before it. The change carries the
    // growth of the longer-lifetime cache write and of the searches since the same message's last
    // reading, the whole figure for a new message.
    fn observe_message(
        &mut self,
        message: &ClaudeMessageUsageObservation,
    ) -> (UsageAxisCounts, UsageRequestFacts) {
        if self
            .open
            .as_ref()
            .is_none_or(|open| open.message_id != message.message_id)
            && let Some(closed) = self.open.take()
        {
            self.finished = self.finished.added(closed.counts);
        }
        let open = self
            .open
            .get_or_insert_with(|| ClaudeMessageUsageObservation {
                message_id: message.message_id.clone(),
                counts: UsageAxisCounts::default(),
                request: ClaudeMessageRequestFacts::default(),
            });
        let read = &message.request;
        let so_far = &open.request;
        let request = UsageRequestFacts {
            cache_write_extended_tokens: growth(
                so_far.cache_write_extended_tokens,
                read.cache_write_extended_tokens,
            ),
            web_search_requests: growth(so_far.web_search_requests, read.web_search_requests),
            ..request_selectors(&message.message_id, read)
        };
        open.raise(message);
        (self.total(), request)
    }

    // A turn's own usage, which the thread's sum reaches at least, with the turn's last message's
    // key and selectors, or none where no message is open.
    fn confirm_turn(&mut self, turn: UsageAxisCounts) -> (UsageAxisCounts, UsageRequestFacts) {
        let total = self.total().larger(self.confirmed.added(turn));
        let request = self
            .open
            .take()
            .map_or_else(UsageRequestFacts::default, |open| {
                request_selectors(&open.message_id, &open.request)
            });
        self.finished = total;
        self.confirmed = total;
        (total, request)
    }
}

// Usage is metered ahead of suppression, so a helper's spend counts though its rows do not; the
// helpers a frame ends complete their child threads.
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
            routed.metered.extend(meter(band, frame));
            complete_ended_helpers(band, frame, routed);
        }
        // The router records a held or quarantined frame itself; an ask travels as a request.
        ThreadFrameRoute::CarveOutInteractiveRequest { .. }
        | ThreadFrameRoute::HeldPendingRegistration
        | ThreadFrameRoute::Quarantined => {}
    }
}

// The change one frame's usage makes to its thread's sum, with what prices its request; `None` for
// a frame that carries none, a thread with no base, or a reading that changes nothing.
fn meter(
    band: &mut ClaudeSessionRoutingBand,
    frame: &ClaudeRoutableFrame,
) -> Option<ClaudeMeteredReading> {
    let observation = &frame.frame.observation;
    let base = band.accountant.base_registers(&frame.thread_id)?;
    let messages = band
        .usage_tally
        .threads
        .entry(frame.thread_id.clone())
        .or_insert_with(|| ClaudeThreadMessages::starting_at(base));
    let (cumulative, request) = match (&observation.message_usage, &observation.cumulative_usage) {
        (Some(message), _) => messages.observe_message(message),
        (None, Some(turn)) => messages.confirm_turn(turn.cumulative),
        (None, None) => return None,
    };
    let delta = band.accountant.meter_reading(CumulativeUsageReading {
        thread_id: frame.thread_id.clone(),
        named_turn_id: None,
        cumulative,
        declared_per_turn: None,
        request,
    })?;
    Some(ClaudeMeteredReading {
        subagent_id: observation.subagent_id.clone(),
        delta,
    })
}

// How far a message's figure so far grew at this reading, the whole figure where none was read
// before; absent where this reading carries none.
fn growth(so_far: Option<u64>, read: Option<u64>) -> Option<u64> {
    read.map(|read| read.saturating_sub(so_far.unwrap_or(0)))
}

// The message `message_id`'s request key and selectors, with no count.
fn request_selectors(message_id: &str, request: &ClaudeMessageRequestFacts) -> UsageRequestFacts {
    UsageRequestFacts {
        model_id: request.model_id.clone(),
        request_key: BoundedText::new(message_id.to_owned()),
        speed: request.speed.clone(),
        processing_region: request.processing_region.clone(),
        ..UsageRequestFacts::default()
    }
}

// Completes the child thread of each helper the frame ends: a `task_notification`'s, and a
// foreground helper's whose helper-tool call a tool result answers, since Claude Code answers that
// call only once the helper finished, whether or not its `task_notification` comes.
fn complete_ended_helpers(
    band: &mut ClaudeSessionRoutingBand,
    frame: &ClaudeRoutableFrame,
    routed: &mut ClaudeRoutedObservation,
) {
    let observation = &frame.frame.observation;
    if let Some(signal) = &observation.subagent_lifecycle
        && signal.signal == ClaudeSubagentSignal::SubagentStop
    {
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
        {
            // The notification can arrive after the next start. Keep the native outcome
            // of this invocation without overriding an explicit terminal task update.
            if observation.completed_helper_id.as_deref() == Some(helper_id.as_str()) {
                start.terminal.get_or_insert(ClaudeHelperOutcome::Completed);
            }
            complete_helper(band, &helper_id, Some(call_id.clone()), routed);
        }
    }
}

// Completes a helper's child thread and reports its end once, for a helper the router held.
fn complete_helper(
    band: &mut ClaudeSessionRoutingBand,
    helper_id: &str,
    parent_tool_call_id: Option<String>,
    routed: &mut ClaudeRoutedObservation,
) {
    let attribution = band.router.child_attribution_for(helper_id).cloned();
    if !band.router.complete_child_thread(helper_id) {
        return;
    }
    band.accountant.release_thread(helper_id);
    band.usage_tally.threads.remove(helper_id);
    if let Some(ChildSpendAttribution::Subagent { subagent_id }) = attribution {
        routed.helper_lifecycle.push(SubagentLifecycleEmission {
            event_type: SubagentLifecycleEventType::Completed,
            subagent_id,
            parent_tool_call_id,
        });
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
