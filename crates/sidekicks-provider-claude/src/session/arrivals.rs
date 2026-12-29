//! One Claude Code session's ordered queue: every frame, request, turn end and exit its process's
//! reader hands over, and every delivery a caller off the session's task makes, in the order they
//! came. One task per live process drains it, awaiting each arrival whole before the next, so a
//! session's deliveries reach the run engine in order. The reader settles control answers and the
//! turn's hold itself and never waits on the task, so the queue is unbounded, as Codex's own
//! client keeps its event queue; its depth is logged once it passes a mark and at each doubling.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::run::failure_cause::TooLongTurnCutFailure;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::delivery::claude_delivery_origin;
use crate::delivery::stream::daemon_ends::ClaudeDaemonEndSettlement;
use crate::delivery::stream::{ClaudeSessionStream, ClaudeSessionStreams};
use crate::event_normalizer::is_claude_result_frame_kind;
use crate::frame_routing::{
    ClaudeConfirmedEnd, ClaudeForkEnd, ClaudeFrameRouting, ClaudeReleasedFrame, ClaudeRoutedFrames,
    ClaudeRoutedObservation,
};
use crate::run::routes::ClaudeBoundRun;
use crate::run::routes::continuation::ClaudeContinuationOpening;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{ClaudeProcessEnd, ClaudeProcessListener, ClaudeStreamFrame};
use crate::session::state::ClaudeSessionRoutingBand;
use crate::session::transport::control::ClaudeControlSubtype;
use crate::session::transport::inbound::{ClaudeControlAnswer, ClaudeInboundRequestEvent};
use crate::spawn::launch::initialize_reply::read_reloaded_commands;
use sidekicks_provider::thread_frame_router::SubagentLifecycleEmission;

pub(crate) mod mirror;
pub(crate) mod task;

pub(crate) use mirror::MirroredRequest;

/// The depth past which a session's queue is logged, then again at each doubling.
const CLAUDE_SESSION_ARRIVALS_DEPTH_MARK: usize = 1_024;

tokio::task_local! {
    // Where a delivery made by the code running now goes, which a session's dialogs read.
    static CLAUDE_DELIVERY_PLACE: ClaudeDeliveryPlace;
}

/// One thing a session's task handles, in the order it arrived.
pub(crate) enum ClaudeSessionArrival {
    /// A stream frame of the session's process, routed on the reader.
    Frame(Box<ClaudeRoutedFrame>),
    /// The lead's turn ended: its settlement follows the turn-ending `result`.
    Terminal,
    /// A request the process sent, or its withdrawal.
    Request(ClaudeInboundRequestEvent),
    /// An echo or withdrawal of a delivery note answer, settled after its write.
    NoteEcho(BoxFuture<'static, ()>),
    /// The process ended; the last arrival.
    Exit(ClaudeProcessEnd),
    /// A delivery a caller off the task made, which keeps its place among the frames.
    Deliver(ClaudeOwnDelivery),
}

/// A stream frame as the reader routed it: the routing band's decision, the helper starts and ends
/// read off it, the output speed its handshake settled, whether a lead `result` ends the turn, and
/// the session's turn as the reader read it.
pub(crate) struct ClaudeRoutedFrame {
    /// The frame.
    pub(crate) frame: ClaudeStreamFrame,
    /// What the routing band read off it.
    pub(crate) routed: ClaudeRoutedObservation,
    /// Whether it is the lead's `result` that ends the turn; a `now` steer's abort ends none.
    pub(crate) is_turn_ending: bool,
    /// The session's turn before the reader released its hold or deferred release for a flag reset.
    pub(crate) turn_at_read: ClaudeTurnAtRead,
}

/// The session's turn as the reader read a frame.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeTurnAtRead {
    /// The run holding it, if a run did.
    pub(crate) lead: Option<ClaudeBoundRun>,
    /// The same reservation even if the writer has since withdrawn the input.
    pub(crate) opening: Option<Arc<ClaudeContinuationOpening>>,
}

/// A delivery a caller off a session's task hands the task.
pub(crate) enum ClaudeOwnDelivery {
    /// A prompt written by this process to its main transcript.
    RecordedPrompt(uuid::Uuid),
    /// The reason for a turn Claude Code started itself, never a sender's receipt.
    ProviderPrompt(mirror::ProviderPrompt),
    /// An agent wake Claude removed without delivering.
    BackgroundWake(mirror::BackgroundWake),
    /// The usage and effort Claude reported for a specific request.
    MirroredRequest(MirroredRequest),
    /// A helper's boundary and any summary joined through the transcript parent chain.
    HelperCompaction(mirror::HelperCompaction),
    /// A completed task that left the background list without a final notification.
    RemovedHelper(SubagentLifecycleEmission, ClaudeConfirmedEnd),
    /// A delivery dispatched in its place; `outcome` takes what the dispatch answered.
    Dispatch {
        /// The delivery, boxed since it is far larger than the other arrivals.
        delivery: Box<InboundDelivery<'static>>,
        /// Where the dispatch's outcome goes; a caller that stopped waiting needs none.
        outcome: oneshot::Sender<Option<InboundOutcome>>,
    },
    /// The daemon's own end of a run settled, so the turn end held for it is dropped or delivered.
    DaemonEnd {
        /// The run.
        run_id: RunId,
        /// How the daemon's end settled.
        settlement: ClaudeDaemonEndSettlement,
        /// Answered once the settlement ran.
        settled: oneshot::Sender<()>,
    },
    /// A message a run carried its turn over for was withdrawn or never written.
    CarriedRelease {
        /// The run.
        run_id: RunId,
    },
    /// Claude Code answered the cut of a run's turn too long for the window, so the run ends with
    /// the failure kept for it.
    TooLongEnd {
        /// The run.
        run_id: RunId,
        /// Why the conversation still holds the turn; `None` once the cut landed.
        cut_failure: Option<TooLongTurnCutFailure>,
        /// The messages the landed cut removed, by uuid.
        removed: Vec<String>,
        /// Answered once the run's end is delivered.
        ended: oneshot::Sender<()>,
    },
}

/// The session task the code running now is on, where a delivery for that session is dispatched
/// in place.
#[derive(Clone)]
pub(crate) struct ClaudeDeliveryPlace {
    /// The session whose task it is.
    session_id: SessionId,
    /// The account the session's process runs on, its stream's own, moved where the session moves
    /// onto another account.
    account: ClaudeProcessAccount,
}

/// The sending half of a session's queue, which its reader and every caller off its task hold.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeArrivalSender {
    session_id: SessionId,
    sender: mpsc::UnboundedSender<ClaudeSessionArrival>,
    depth: Arc<QueueDepth>,
}

/// The receiving half, which the session's task drains.
#[derive(Debug)]
pub(crate) struct ClaudeArrivalReceiver {
    session_id: SessionId,
    receiver: mpsc::UnboundedReceiver<ClaudeSessionArrival>,
    /// A restart during undo waits for the queue to record the new binding.
    pub(crate) restart_fence: Option<watch::Receiver<bool>>,
    depth: Arc<QueueDepth>,
}

// How deep a queue is, and the depth at which it is next logged.
#[derive(Debug)]
struct QueueDepth {
    items: AtomicUsize,
    next_mark: AtomicUsize,
}

/// What a session's task does with each arrival, and the timed work the arrivals leave: streamed
/// text pieces and held tool results come due without a new frame.
pub(crate) trait ClaudeSessionArrivalHandler: Send {
    /// Handles one arrival whole.
    fn arrive(&mut self, arrival: ClaudeSessionArrival) -> BoxFuture<'_, ()>;

    /// When timed work next comes due, `None` when none waits.
    fn next_deadline(&self) -> Option<Instant>;

    /// Does the timed work due at `now`.
    fn deadline_reached(&mut self, now: Instant) -> BoxFuture<'_, ()>;
}

/// Where one process's reader hands what it reads: each frame routed through the session's band
/// under its lock, then queued with what routing read off it, and a turn-ending lead `result`
/// followed by the turn's settlement.
pub(crate) struct ClaudeSessionListener {
    session_id: SessionId,
    provider_session_id: String,
    band: Arc<Mutex<ClaudeSessionRoutingBand>>,
    routing: Arc<ClaudeFrameRouting>,
    stream: Arc<ClaudeSessionStream>,
    arrivals: ClaudeArrivalSender,
    // The reader's verdict on the lead `result` it is reading and the turn as it was before the
    // reader released it, so the queued frame carries the same verdict and turn and a holder that
    // took the turn since is not handed that `result`.
    turn_ending: Mutex<Option<(bool, ClaudeTurnAtRead)>>,
}

/// Delivers `delivery` in `session_id`'s order among its process's frames: in place on the
/// session's own task, queued onto that task from anywhere else, and straight to `dispatch` only
/// when the session has no stream left to order it. The delivery is handed over before the
/// returned future is first polled, which answers its outcome.
pub(crate) fn deliver_in_session_order<'dispatch>(
    dispatch: &'dispatch dyn InboundDispatch,
    streams: &ClaudeSessionStreams,
    session_id: SessionId,
    delivery: InboundDelivery<'static>,
) -> BoxFuture<'dispatch, Option<InboundOutcome>> {
    if let Ok(place) = CLAUDE_DELIVERY_PLACE.try_with(Clone::clone)
        && place.session_id == session_id
    {
        let origin = claude_delivery_origin(place.account.read(), None);
        return dispatch_delivery(dispatch, origin, delivery).boxed();
    }
    match streams.get(session_id) {
        Some(stream) => stream.arrivals().dispatch(delivery).boxed(),
        None => dispatch_delivery(dispatch, claude_delivery_origin(None, None), delivery).boxed(),
    }
}

/// A new queue for `session_id`'s process.
pub(crate) fn claude_session_arrivals(
    session_id: SessionId,
) -> (ClaudeArrivalSender, ClaudeArrivalReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let depth = Arc::new(QueueDepth {
        items: AtomicUsize::new(0),
        next_mark: AtomicUsize::new(CLAUDE_SESSION_ARRIVALS_DEPTH_MARK),
    });
    (
        ClaudeArrivalSender {
            session_id,
            sender,
            depth: Arc::clone(&depth),
        },
        ClaudeArrivalReceiver {
            session_id,
            restart_fence: None,
            receiver,
            depth,
        },
    )
}

impl QueueDepth {
    // Counts one item taken; a drained queue logs its next burst from the first mark again.
    fn taken(&self) {
        if self.items.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.next_mark
                .store(CLAUDE_SESSION_ARRIVALS_DEPTH_MARK, Ordering::Relaxed);
        }
    }
}

impl ClaudeArrivalSender {
    /// The session the queue is for.
    pub(crate) fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Queues `arrival`; `false` when the session's task has ended, so nothing reads it.
    pub(crate) fn push(&self, arrival: ClaudeSessionArrival) -> bool {
        // Counted before the send, so the task never takes an item the count does not hold yet.
        let depth = self.depth.items.fetch_add(1, Ordering::Relaxed) + 1;
        if self.sender.send(arrival).is_err() {
            self.depth.items.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        let mark = self.depth.next_mark.load(Ordering::Relaxed);
        if depth >= mark
            && self
                .depth
                .next_mark
                .compare_exchange(
                    mark,
                    mark.saturating_mul(2),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            tracing::debug!(
                session_id = %self.session_id,
                depth,
                "a Claude Code session's queue is deep; its task is behind its process"
            );
        }
        true
    }

    /// Queues `delivery` now, before the returned future is first polled, to be dispatched in its
    /// place on the session's task, and answers its outcome once the task reaches it; `None` when
    /// the task ended first.
    pub(crate) fn dispatch(
        &self,
        delivery: InboundDelivery<'static>,
    ) -> impl Future<Output = Option<InboundOutcome>> + Send + 'static {
        let (outcome, answered) = oneshot::channel();
        let is_queued = self.push(ClaudeSessionArrival::Deliver(ClaudeOwnDelivery::Dispatch {
            delivery: Box::new(delivery),
            outcome,
        }));
        async move {
            if !is_queued {
                return None;
            }
            answered.await.ok().flatten()
        }
    }
}
/// Drains `receiver` into `handler` until its `Exit` is handled or every sender is gone, each
/// arrival and each deadline awaited whole before the next, as the session's own place for a
/// process running on the account `account` names now.
pub(crate) async fn drain_claude_session_arrivals(
    mut receiver: ClaudeArrivalReceiver,
    handler: &mut impl ClaudeSessionArrivalHandler,
    account: ClaudeProcessAccount,
) {
    // The queue drops the fence before closing an unrecorded fork. Drain only its exit so
    // shutdown can reap it without ever delivering on an unknown binding.
    let is_recorded = match receiver.restart_fence.take() {
        Some(mut fence) => fence.wait_for(|recorded| *recorded).await.is_ok(),
        None => true,
    };
    let place = ClaudeDeliveryPlace {
        session_id: receiver.session_id,
        account,
    };
    loop {
        let deadline = handler.next_deadline();
        // The deadline first, so timed work comes due on time during a burst of arrivals.
        let arrival = tokio::select! {
            biased;
            () = sleep_until_due(deadline) => {
                place
                    .clone()
                    .scope(handler.deadline_reached(Instant::now()))
                    .await;
                continue;
            }
            arrival = receiver.receiver.recv() => arrival,
        };
        let Some(arrival) = arrival else {
            return;
        };
        receiver.depth.taken();
        let is_exit = matches!(arrival, ClaudeSessionArrival::Exit(_));
        if is_recorded || is_exit {
            place.clone().scope(handler.arrive(arrival)).await;
        }
        if is_exit {
            return;
        }
    }
}

impl ClaudeDeliveryPlace {
    // Runs `work` on this session's task, so the deliveries it makes for the session go in place.
    async fn scope<Output>(self, work: impl Future<Output = Output>) -> Output {
        CLAUDE_DELIVERY_PLACE.scope(self, work).await
    }
}

// Waits until `deadline`, or forever when there is none.
async fn sleep_until_due(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl ClaudeSessionListener {
    /// A listener for the process running under `provider_session_id`, routing through `band`
    /// and queuing onto `arrivals`.
    pub(crate) fn new(
        provider_session_id: String,
        band: Arc<Mutex<ClaudeSessionRoutingBand>>,
        routing: Arc<ClaudeFrameRouting>,
        stream: Arc<ClaudeSessionStream>,
        arrivals: ClaudeArrivalSender,
    ) -> Self {
        Self {
            session_id: arrivals.session_id(),
            provider_session_id,
            band,
            routing,
            stream,
            arrivals,
            turn_ending: Mutex::new(None),
        }
    }

    fn flush_fork_boundary(&self, starts: bool, ends: bool) {
        if starts {
            loop {
                let start = lock(&self.band).take_fork_start();
                let Some(frame) = start else { break };
                self.route_frame(frame);
            }
        }
        if ends {
            loop {
                let held = lock(&self.band).take_woken_end(None);
                let Some(end) = held else { break };
                self.release_fork_end(end);
            }
        }
    }

    fn release_fork_end(&self, end: ClaudeForkEnd) {
        match end {
            ClaudeForkEnd::Notification(frame) => self.route_frame(*frame),
            ClaudeForkEnd::Removed(id, end) => {
                let emission = lock(&self.band).finish_removed_helper(&id, &end);
                if let Some(emission) = emission {
                    self.flush_helper_compaction(&id);
                    self.arrivals.push(ClaudeSessionArrival::Deliver(
                        ClaudeOwnDelivery::RemovedHelper(emission, end),
                    ));
                    self.stream.helper_changed();
                }
            }
        }
    }

    fn route_frame(&self, frame: ClaudeStreamFrame) {
        let ClaudeRoutedFrames {
            frame,
            routed,
            released_helper_frames,
        } = {
            let mut band = lock(&self.band);
            self.routing
                .route_frame(&mut band, self.session_id, &self.provider_session_id, frame)
        };
        if !routed.helper_lifecycle.is_empty() || frame.observation.helper_task_runs.is_some() {
            self.stream.helper_changed();
        }
        let is_lead_result = frame.observation.subagent_id.is_none()
            && is_claude_result_frame_kind(&frame.observation.frame_kind);
        // A result belongs to the turn at read time, even if a new turn has taken the route.
        let decided = if is_lead_result {
            lock(&self.turn_ending).take()
        } else {
            // A held notification released by this result still belongs to its turn.
            lock(&self.turn_ending)
                .as_ref()
                .map(|(_, turn)| (false, turn.clone()))
        };
        let (is_turn_ending, turn_at_read) = decided.unwrap_or_else(|| {
            let at_read = self.stream.turn_at_read();
            let ending = is_lead_result
                && self.stream.is_turn_ending(
                    &frame.text,
                    frame.observation.result_input_uuid,
                    at_read.lead.as_ref(),
                );
            (ending, at_read)
        });
        let started = frame
            .observation
            .subagent_lifecycle
            .as_ref()
            .filter(|start| start.backgrounded.is_some())
            .map(|start| start.subagent_id.clone());
        self.flush_ended_compactions(&routed);
        self.arrivals
            .push(ClaudeSessionArrival::Frame(Box::new(ClaudeRoutedFrame {
                frame,
                routed,
                is_turn_ending,
                turn_at_read: turn_at_read.clone(),
            })));
        // Both channels can have rows before registration. A native result needs
        // its earlier mirrored opening before it can close the tool on screen.
        let entries = started
            .as_deref()
            .map_or_else(Vec::new, |id| lock(&self.band).take_fork_entries(id));
        let mut pending = entries.iter();
        for ClaudeReleasedFrame {
            earlier_mirrors,
            frame,
            routed,
        } in released_helper_frames
        {
            let consumed = entries.len() - pending.len();
            for raw in pending
                .by_ref()
                .take(earlier_mirrors.saturating_sub(consumed))
            {
                self.release_fork_entry(raw);
            }
            self.flush_ended_compactions(&routed);
            self.arrivals
                .push(ClaudeSessionArrival::Frame(Box::new(ClaudeRoutedFrame {
                    frame,
                    routed,
                    is_turn_ending: false,
                    turn_at_read: turn_at_read.clone(),
                })));
        }
        for raw in pending {
            self.release_fork_entry(raw);
        }
        if is_turn_ending {
            self.arrivals.push(ClaudeSessionArrival::Terminal);
        }
    }
}

impl ClaudeStreamFrame {
    fn conflicts_with_session(&self, session: &str) -> bool {
        let observed = &self.observation;
        (matches!(observed.frame_kind.as_str(), "user" | "assistant")
            || observed.command.is_some()
            || observed.helper_task_runs.is_some()
            || observed.subagent_lifecycle.is_some()
            || is_claude_result_frame_kind(&observed.frame_kind))
            && observed
                .provider_session_id
                .as_deref()
                .is_some_and(|id| id != session)
    }
}

impl ClaudeProcessListener for ClaudeSessionListener {
    fn commands(&self) -> Option<Arc<crate::handshake_register::commands::ClaudeCommands>> {
        Some(Arc::clone(&lock(&self.band).commands))
    }

    fn callback_at_read(
        &self,
        observation: &super::transport::declarations::ClaudeInboundFrameObservation,
    ) -> Option<super::mcp_server_readings::ClaudeCallbackAtRead> {
        let callback = self
            .stream
            .callback_at_read(observation.subagent_id.is_none())?;
        callback.register_helper(&lock(&self.band), observation);
        Some(callback)
    }

    fn note_permission_mode(&self, word: &str, kind: &str) {
        self.stream
            .permission_mode()
            .note_report(word, kind, &self.stream.provider_account_id());
    }

    fn observe_answer(&self, subtype: ClaudeControlSubtype, answer: &mut ClaudeControlAnswer) {
        answer.permission_reports = Some(self.stream.permission_mode().report_changes());
        if subtype == ClaudeControlSubtype::ReloadPlugins
            && let Some(commands) = read_reloaded_commands(answer.response.as_deref())
        {
            lock(&self.band).commands.replace(commands);
        }
    }

    fn take_frame(&self, mut frame: ClaudeStreamFrame) {
        let session = &self.provider_session_id;
        let observation = &frame.observation;
        if observation.frame_kind == "transcript_mirror" {
            self.take_mirror(&frame.text);
            return;
        }
        if frame.conflicts_with_session(session) {
            // A conflicting first reply must still fail the pending resume. It cannot
            // close a turn, consume a prompt receipt or alter any child registration.
            if observation.subagent_id.is_none()
                && observation
                    .provider_session_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
            {
                self.arrivals
                    .push(ClaudeSessionArrival::Frame(Box::new(ClaudeRoutedFrame {
                        frame,
                        routed: ClaudeRoutedObservation::quarantined(Instant::now()),
                        is_turn_ending: false,
                        turn_at_read: self.stream.turn_at_read(),
                    })));
            }
            return;
        }
        self.flush_fork_boundary(
            observation.frame_kind != "system/task_started",
            observation.subagent_id.is_none()
                && (is_claude_result_frame_kind(&observation.frame_kind)
                    || observation.command.is_some()),
        );
        if observation.frame_kind == "system/task_started" {
            let prior = lock(&self.band).take_replaced_end(observation);
            if let Some(end) = prior {
                self.release_fork_end(end);
            }
        }
        if observation.subagent_id.is_none()
            && (observation.command.is_some()
                || is_claude_result_frame_kind(&observation.frame_kind))
        {
            let input = ClaudeSessionRoutingBand::read_command_start(&frame, session).and_then(
                |(uuid, input)| {
                    self.stream
                        .lock_prompts()
                        .take_typed_command(self.session_id, uuid)
                        .then_some(input)
                },
            );
            let held = lock(&self.band).advance_command(Some(&frame), input);
            for end in held {
                self.release_fork_end(end);
            }
        }
        let ready = {
            let mut band = lock(&self.band);
            if !band.accepts_fork_row(session, &mut frame) {
                return;
            }
            band.defer_fork_frame(frame, session)
        };
        if let Some(frame) = ready {
            self.route_frame(frame);
        } else {
            self.stream.helper_changed();
        }
    }

    fn take_request(&self, event: ClaudeInboundRequestEvent) {
        self.flush_fork_boundary(true, false);
        self.arrivals.push(ClaudeSessionArrival::Request(event));
    }

    fn take_exit(&self, end: ClaudeProcessEnd) {
        self.flush_fork_boundary(true, true);
        let held = lock(&self.band).advance_command(None, None);
        for notification in held {
            self.release_fork_end(notification);
        }
        self.flush_pending_compactions();
        self.arrivals.push(ClaudeSessionArrival::Exit(end));
    }

    fn is_turn_ending(&self, frame: &ClaudeStreamFrame) -> bool {
        if frame.conflicts_with_session(&self.provider_session_id) {
            return false;
        }
        let before_release = self.stream.turn_at_read();
        let is_turn_ending = self.stream.is_turn_ending(
            &frame.text,
            frame.observation.result_input_uuid,
            before_release.lead.as_ref(),
        );
        *lock(&self.turn_ending) = Some((is_turn_ending, before_release));
        is_turn_ending
    }
}
