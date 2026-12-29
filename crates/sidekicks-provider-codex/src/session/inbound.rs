//! One Codex session's inbound queue: the frames and asks a service's reader routed to the
//! session, and the completed responses the driver's export drain handed it, in arrival order,
//! handed off the reader so it never waits on a session. The reader
//! serves every session on the service and Codex drops a client that falls 32,768 messages behind,
//! so the queue is unbounded, as Codex's own client keeps its event queue, and its depth is logged
//! once it passes a mark and again at each doubling. One task per session drains it, awaiting each
//! item before the next, so the session's events keep their order, and the driver's calls on the
//! session's record take their place among its frames.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::BoxFuture;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::command::helper_background::HelperBackgroundParams;
use sidekicks_provider::driver::contract::account::{FirstRequestAfterMove, MoveTarget};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::{
    HelperRewind, HelperRewindResult, IdleHelperSend,
};
use sidekicks_provider::driver::record_reading::WrittenItems;
use sidekicks_provider::driver::run_control::ReattachedHelper;
use sidekicks_provider::driver::session_control::{
    MoveSessionToForkParams, MoveSessionToForkResult, ResumedRunHalt,
};
use sidekicks_provider::run::posture::RunDelivery;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::app_server_protocol::ITEM_COMPLETED_METHOD;
use crate::output_speed::CodexSettledOutputSpeed;
use crate::run::control::record::CodexRunControlCall;
use crate::run::faster_model_retry::CodexRetryStopAnswer;
use crate::run::helper_move::CodexHelperMove;
use crate::run::start::record::{
    CodexAcceptedTurn, CodexTurnAuthority, CodexTurnBegin, CodexTurnBeginAnswer,
    CodexTurnStartOutcome,
};
use crate::run::steer::CodexSteerSend;
use crate::run::turn_end_waiters::{CodexTurnWait, CodexTurnWaitAnswer};
use crate::server_requests::{CodexInboundServerRequest, CodexServerRequestDecision};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::calls::CodexSessionReading;
use crate::session::errors::CodexError;
use crate::session::establishment::CodexInPlaceOutcome;
use crate::session::establishment::answer_steer::CodexAnswerTarget;
use crate::session::establishment::continuation::receipt::AnswerEcho;
use crate::session::establishment::helpers::CodexReopenedHelper;
use crate::session::lifecycle_call::CodexLifecycleCall;
use crate::session::recovery::dropped_turns::CodexDroppedTurns;
use crate::session::recovery::in_place_resume::CodexInPlaceResumeCall;
use crate::session::rewind::CodexMessageTurn;
use crate::session::state::CodexSteerContent;
use crate::telemetry::exported_response::CodexExportedResponse;
use crate::transport::connection::{CodexAppServerConnection, CodexForgottenRequest};

/// The depth past which a session's queue is logged, then again at each doubling.
const CODEX_SESSION_INBOUND_DEPTH_MARK: usize = 512;

/// A notification as it was received, kept intact through resume holds and session queues.
#[derive(Clone, Debug)]
pub(crate) struct CodexNotification {
    /// The notification's method.
    pub(crate) method: String,
    /// Its params, `null` when it sent none.
    pub(crate) params: Box<RawValue>,
    /// The limit the payer reported by the time a potential error arrived.
    pub(crate) usage: crate::usage_limit_signal::CodexFailureLimit,
}

impl CodexNotification {
    /// A local event, a reconstructed notification or a broadcast carries no turn limit.
    pub(crate) fn without_limit(method: String, params: Box<RawValue>) -> Self {
        Self {
            method,
            params,
            usage: None,
        }
    }
}

/// One item routed to a session: by a service's reader, or by the driver's export drain.
pub(crate) enum CodexSessionInbound {
    /// A notification, with its params as sent.
    Frame(CodexNotification),
    /// An ask, whose decision the connection waits for.
    Ask {
        /// The ask.
        request: CodexInboundServerRequest,
        /// Where the decision goes; a dropped sender refuses the ask.
        decision: oneshot::Sender<Result<CodexServerRequestDecision, DriverError>>,
    },
    /// Asks a closed connection let go of, whose cards are withdrawn.
    AsksWithdrawn {
        /// Each ask let go of.
        dropped: Vec<CodexForgottenRequest>,
    },
    /// A conversation the session moved off is held for the commands it still runs, its frames
    /// admitted as the session's own, or let go of; queued so the frames around it keep their
    /// place.
    HeldThread {
        /// The conversation.
        thread_id: String,
        /// Whether it is held, rather than let go of.
        is_held: bool,
    },
    /// A side question's copy on the conversation was let go, so a turn of it that never
    /// completed ends.
    SideQuestionReleased {
        /// The copy's conversation.
        thread_id: String,
    },
    /// A call the driver makes on the session's record, run on the session's task in its place
    /// among the frames.
    Call(CodexSessionCall),
    /// A call of the driver's own on the record: its close and let-go, a level or mode move, a
    /// side question, and its compaction's mark, withdrawal and reads.
    Lifecycle(CodexLifecycleCall),
    /// The session moved onto another account where the switching service acknowledged it among
    /// the frames, so the spend metered before it stays on the account it left.
    AccountMoved(CodexAccountMove),
    /// The completed responses one hand-over stated on the session's threads: an export's, or a
    /// rollout file's one read, priced together.
    ExportedResponses(Vec<CodexExportedResponse>),
}

/// A session's move onto another account, queued at the place among its frames where the service
/// acknowledged it.
pub(crate) struct CodexAccountMove {
    /// The supervisor whose ordered login acknowledgment this move follows.
    pub(crate) service: CodexServiceId,
    /// The conversation whose binding moved.
    pub(crate) target: MoveTarget,
    /// The account the session moved onto.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The bindings this login moves or hands back alongside the session's current record.
    pub(crate) bindings: crate::lifecycle::account_move::CodexMoveBindings,
    /// Where the binding move answers a waiting switch after the prior spend is recorded.
    pub(crate) moved: oneshot::Sender<crate::service::switching::CodexBindingMoveResult>,
    /// A conversation the switch did not name reports its own move.
    pub(crate) report: Option<CodexMoveReport>,
}

/// Information the daemon needs to record an attached conversation's move.
pub(crate) struct CodexMoveReport {
    /// The person whose switch moved the session without naming it; `None` where no switch did.
    pub(crate) actor: Option<DeviceId>,
    /// Where the first request of a session a switch moved without naming it settles, where the
    /// switch watches it; the move recorded for the session carries it.
    pub(crate) first_request: Option<oneshot::Receiver<Result<FirstRequestAfterMove, DriverError>>>,
}

/// Why the session may reopen this helper on its own queue.
pub(crate) enum CodexHelperReopen {
    /// The session's persisted helper tree names this thread.
    Restored {
        /// The helper role retained in the persisted tree, if recorded.
        role: Option<String>,
    },
    /// A direct input verified native ancestry on this exact conversation and dial.
    Direct {
        /// The native parent on the verified path to this session.
        parent: String,
        /// The root conversation of this helper.
        root: String,
        /// The payer when the recipient was selected.
        account: ProviderAccountId,
        /// Where Codex reported its ancestry.
        connection: Arc<CodexAppServerConnection>,
    },
}

/// A changing login must settle outside the actor before it can select a helper.
pub(crate) type IdleHelperSelection = Result<Option<IdleHelperSend>, BoxFuture<'static, ()>>;

/// A call on a session's record, each answering on its own `reply`; a dropped `reply` means the
/// session's task let the record go first.
pub(crate) enum CodexSessionCall {
    /// Registers a steer on the run's live turn before it is written.
    RegisterSteer {
        /// The run the steer goes to.
        run_id: RunId,
        /// The original turn or caller to verify before selecting the connection.
        target: Option<crate::intervention::CodexSteerTarget>,
        /// The original owner of a held answer. Ordinary steers have no adoption.
        held: Option<Arc<CodexAnswerTarget>>,
        /// The steered message's id.
        message_id: QueueItemId,
        /// What the steer carries.
        content: CodexSteerContent,
        /// Where the registered steer, or its refusal, goes.
        reply: oneshot::Sender<Result<CodexSteerSend, DriverError>>,
    },
    /// Begins the person's move of a helper to the background.
    BeginHelperMove {
        /// The helper moved.
        params: HelperBackgroundParams,
        /// Where the begun move, `None` when there is nothing to move it out of, or its refusal
        /// goes.
        reply: oneshot::Sender<Result<Option<CodexHelperMove>, DriverError>>,
    },
    /// Settles a move once Codex answered its note.
    SettleHelperMove {
        /// The note's id.
        note_id: QueueItemId,
        /// Whether Codex took the note.
        is_taken: bool,
        /// Answered once the move is settled.
        reply: oneshot::Sender<()>,
    },
    /// Lets go of a helper Codex answered `thread not found` for: its routing, its delivery's
    /// memory of it and its stop.
    LetGoHelper {
        /// The helper's conversation.
        helper_thread_id: String,
        /// Answered once it is let go.
        reply: oneshot::Sender<()>,
    },
    /// Restores the moves of the helpers the store holds in the background after a restart.
    RestoreHelperMoves {
        /// The helpers' conversations.
        moved_helper_thread_ids: Vec<String>,
        /// Answered once each move is restored.
        reply: oneshot::Sender<()>,
    },
    /// Takes back a steer Codex did not take.
    WithdrawSteer {
        /// The turn it was registered on.
        turn_id: String,
        /// The steered message's id.
        message_id: QueueItemId,
    },
    /// Takes the mark that the lead's held continuation ended before the steer of the person's
    /// answers was sent, so the answers are owed a turn of their own.
    TakeAnswerTurnOwed {
        /// The original steer target, including when its end remains buffered.
        turn_id: String,
        /// The binding that accepted the conversation.
        target: Arc<CodexAnswerTarget>,
        /// The lead.
        run_id: RunId,
        /// Whether the mark was there.
        reply: oneshot::Sender<bool>,
    },
    /// Registers a wait on the session's turns.
    WaitForTurns {
        /// What the wait waits for.
        wait: CodexTurnWait,
        /// Where the wait's own answer channel goes.
        reply: oneshot::Sender<oneshot::Receiver<CodexTurnWaitAnswer>>,
    },
    /// Updates the installed pack and schedules a fork for changes to native switches.
    RefreshSkills {
        /// The person requested a reload, including an unchanged skill pack.
        force_reload: bool,
        /// Whether this conversation needs a new command listing.
        reply: oneshot::Sender<Result<bool, CodexError>>,
    },
    /// Runs the fork onto a changed config the session owes, once the caller claimed its slot.
    ConfigFork {
        /// Where `true` goes once the session moved onto the fork, `false` when it owed none or a
        /// turn was in flight, or the fork's failure.
        reply: oneshot::Sender<Result<bool, CodexError>>,
    },
    /// Moves the session onto a fork after a recorded boundary, once the caller claimed its slot.
    MoveToFork {
        /// The boundary and the binding the fork moves.
        params: MoveSessionToForkParams,
        /// Where the move's result, or its failure, goes.
        reply: oneshot::Sender<Result<MoveSessionToForkResult, CodexError>>,
    },
    /// Checks a goal before changing its conversation or sending an active objective.
    PrepareGoal {
        /// The original conversation.
        thread_id: String,
        /// The paid connection kept through the replacement.
        connection: Arc<CodexAppServerConnection>,
        /// The run admitted for the goal, if the daemon opened one.
        opening: Option<(RunId, RunDelivery)>,
        /// Only dispatch can consume the opening's receipt.
        is_dispatch: bool,
        /// Whether the goal can run here or needs a fresh thread.
        reply: oneshot::Sender<Result<CodexTurnAuthority, CodexError>>,
    },
    /// Takes a turn's start on the record, before its request goes.
    BeginTurnStart {
        /// The run, its turn and its binding.
        begin: Box<CodexTurnBegin>,
        /// Where the start goes, or what holds it back.
        reply: oneshot::Sender<CodexTurnBeginAnswer>,
    },
    /// Settles a turn's start with Codex's outcome.
    SettleTurnStart {
        /// The run.
        run_id: RunId,
        /// What the start's acceptance changes.
        accepted: Box<CodexAcceptedTurn>,
        /// How the start went at Codex.
        outcome: CodexTurnStartOutcome,
        /// Where the speed a turn that already ended settled at goes, or the start's failure.
        reply: oneshot::Sender<Result<Option<CodexSettledOutputSpeed>, CodexError>>,
    },
    /// Hold a conflicting run's real ends until the question commits.
    HaltResumed {
        /// The binding and run to recheck before any interrupt.
        halt: ResumedRunHalt,
        /// The original dial, for checking which deliveries it still holds.
        reply: oneshot::Sender<Result<(Arc<CodexAppServerConnection>, bool), DriverError>>,
    },
    /// Releases notifications once the resumed record's missing steps are stored.
    ReleaseResumed {
        /// Only the actor still on this binding may release its frames.
        binding_id: RuntimeBindingId,
        /// The rows the record already supplied on each run.
        written_items: WrittenItems,
        /// Whether the delivery hold stayed within its bounds.
        reply: oneshot::Sender<
            Result<(), super::resumed_delivery_hold::CodexResumedDeliveryHoldFailure>,
        >,
    },
    /// Takes a closing conversation's handlers while all its helpers still have their roles.
    ReadClosingHooks {
        /// Each agent's own saved hooks, including those of resting helpers.
        reply: oneshot::Sender<Vec<crate::hooks::agents::AgentHookTarget>>,
    },
    /// Select only an already-known resting conversation. No native requests.
    SelectIdleHelper {
        /// The last own run and its parent from the session tree.
        target: sidekicks_provider::driver::native_helpers::IdleHelperTarget,
        /// Distinguish a changing login from a helper that is no longer available.
        reply: oneshot::Sender<IdleHelperSelection>,
    },
    /// Start a v1 helper's next turn only while it has a live carrier on this binding.
    ContinueHelper {
        /// The original conversation and login.
        target: Box<crate::session::controls::IdleConversation>,
        /// An accepted action or a message for this helper.
        input: crate::session::controls::IdleHelperInput,
        /// A queued opening still needs its own echo after the turn starts.
        reply: oneshot::Sender<
            Result<Option<crate::delivery::children::later_runs::HelperOpening>, CodexError>,
        >,
    },
    /// Freeze the overlap with one history scan and return its pending native admissions.
    FinishHistoryScan {
        /// Physical connection the history came from.
        connection: Arc<CodexAppServerConnection>,
        /// The lead or helper whose history was listed.
        thread_id: String,
        /// Pairs of native child thread and call id.
        reply: oneshot::Sender<HashSet<(String, String)>>,
    },
    /// Reads what a turn the daemon starts and `Allow once` act on.
    ReadSession {
        /// A conversation whose load the reading answers, the session's own when `None`.
        thread_id: Option<String>,
        /// Where the reading goes.
        reply: oneshot::Sender<CodexSessionReading>,
    },
    /// Reopens the conversation of a helper or a stored approval under the session's settings.
    ReopenThread {
        /// The conversation to reopen.
        thread_id: String,
        /// The helper's ownership at the original request.
        source: CodexHelperReopen,
        /// The service's resume reply, or its failure.
        reply: oneshot::Sender<Result<Box<RawValue>, CodexError>>,
    },
    /// A call of run control: an interrupt, a pause or a continue.
    RunControl(CodexRunControlCall),
    /// Restores a helper re-attached after a restart, its conversation reopened: bound to its
    /// child run and registered in the session's routing.
    RestoreHelper {
        /// The helper, as the session's tree holds it.
        helper: Box<ReattachedHelper>,
        /// What was already metered on its conversation, which its usage is based on.
        prior_emitted: UsageAxisCounts,
        /// The role, turn, model and multi-agent tools named by this very reopen.
        reopened: Box<CodexReopenedHelper>,
        /// Answered once it is restored.
        reply: oneshot::Sender<()>,
    },
    /// Marks a held turn retried and takes its route, before its interrupt goes out.
    StopTurnForRetry {
        /// The run.
        run_id: RunId,
        /// The held turn.
        turn_id: String,
        /// The faster model the person confirmed.
        model: ProviderToken,
        /// Where what the retry sends again goes, or why it is refused.
        reply: oneshot::Sender<CodexRetryStopAnswer>,
    },
    /// Gives a retried turn Codex did not stop back to its run.
    RestoreRetriedTurn {
        /// The run.
        run_id: RunId,
        /// The held turn.
        turn_id: String,
        /// Where `true` goes when the turn runs on as the run's.
        reply: oneshot::Sender<bool>,
    },
    /// Drops every turn the session held on a service whose process ended, with what waits on
    /// them, ends the status sink's leg that ran there, and answers the runs they belonged to and
    /// the binding they ran under.
    DropTurns {
        /// Ignore the exit if this queue has already moved to another service.
        service: CodexServiceId,
        /// Where the dropped runs and the binding go.
        reply: oneshot::Sender<CodexDroppedTurns>,
    },
    /// Resumes the session's conversation in place on `service`, once the caller claimed the slot,
    /// and ends the turns the resume lists as ended that the session still owed an end.
    ResumeInPlace {
        /// The resume.
        resume: Box<CodexInPlaceResumeCall>,
        /// Where the resume's result, and why it failed where it did, goes.
        reply: oneshot::Sender<CodexInPlaceOutcome>,
    },
    /// Ends the helper reopen waits an earlier move left, once a move claimed the slot and before
    /// it lets the session's conversations go, and answers each helper they left that a service
    /// still holds loaded, by that service.
    TakeHelperReopenWaits {
        /// Where those helpers go.
        reply: oneshot::Sender<HashMap<String, Arc<CodexService>>>,
    },
    /// Reopens a helper a move let go once the service that held it unloaded it, or its wait ran
    /// out, where the session still runs on the service the move reopens it on, no later move took
    /// the wait over and the record still binds its child run.
    ReopenHelper {
        /// The helper's conversation.
        thread_id: String,
        /// The service the session ran on when the move began the wait.
        service_id: CodexServiceId,
    },
    /// Check or undo only a named native helper's unmatched suffix.
    RevertHelper {
        /// The reviewed account, ancestry and turn.
        target: Box<HelperRewind>,
        /// Whether to send the native revert.
        apply: bool,
        /// The native capability or result.
        reply: oneshot::Sender<Result<HelperRewindResult, CodexError>>,
    },
    /// Cuts the conversation back to before `turn_id` with `thread/revert`, once the caller
    /// claimed the slot.
    RevertBefore {
        /// The conversation the caller read the turn on.
        thread_id: String,
        /// The first turn the cut drops.
        turn_id: String,
        /// Where `false` goes when the session moved to another conversation meanwhile, or the
        /// cut's failure.
        reply: oneshot::Sender<Result<bool, CodexError>>,
    },
    /// Reads the turn one of the person's messages started, from what the session recorded.
    ReadMessageTurn {
        /// The message's id.
        message_id: String,
        /// Where the turn and the conversation it is on go; the turn `None` when the session
        /// recorded none for the message.
        reply: oneshot::Sender<CodexMessageTurn>,
    },
    /// Records the turn of one of the person's messages a conversation's history listed.
    RecordMessageTurn {
        /// The conversation the history was read on.
        thread_id: String,
        /// The message's id.
        message_id: String,
        /// The turn Codex listed holding it.
        turn_id: String,
    },
    /// Brings the record to a cut before one of the person's messages that Codex already made,
    /// as a landed `RevertBefore` leaves it.
    AdoptCut {
        /// The conversation the turns were listed on.
        thread_id: String,
        /// Every turn Codex lists, oldest first.
        listed_turn_ids: Vec<String>,
        /// The message the cut took.
        message_id: String,
    },
    /// Forks the conversation to just before a retried turn on the faster model, once the caller
    /// claimed the slot.
    ForkForRetry {
        /// The retried turn.
        turn_id: String,
        /// The faster model.
        model: String,
        /// The run's binding, pointed at the fork.
        binding_id: RuntimeBindingId,
        /// Where the fork's failure goes.
        reply: oneshot::Sender<Result<(), CodexError>>,
    },
}

/// The sending half of one session's queue, which each service the session runs on holds.
#[derive(Clone, Debug)]
pub(crate) struct CodexSessionInboundSender {
    /// Observe a held answer before the resume compare can buffer its notification.
    pub(crate) answer_echo: Arc<AnswerEcho>,
    /// An independent conversation owns its own transition queue, even on the lead's service.
    pub(crate) agent_slots: Option<std::sync::Weak<crate::session::slots::CodexSessionSlots>>,
    /// The owner of this queue across thread forks and service changes.
    pub(crate) target: MoveTarget,
    // Only this conversation's next model request waits after a failed binding write.
    binding_hold: watch::Sender<usize>,
    sender: mpsc::UnboundedSender<CodexSessionInbound>,
    depth: Arc<QueueDepth>,
}

/// The receiving half, which the session's task drains.
#[derive(Debug)]
pub(crate) struct CodexSessionInboundReceiver {
    receiver: mpsc::UnboundedReceiver<CodexSessionInbound>,
    depth: Arc<QueueDepth>,
}

/// How deep a queue is, and the depth at which it is next logged.
#[derive(Debug)]
struct QueueDepth {
    items: AtomicUsize,
    next_mark: AtomicUsize,
}

/// What a session's task does with each item of its queue, and the timed work the items leave:
/// streamed text pieces and frames the reorder buffer holds come due without a new frame.
pub(crate) trait CodexSessionInboundHandler: Send {
    /// Handles one notification.
    fn frame(&mut self, frame: CodexNotification) -> BoxFuture<'_, ()>;

    /// Decides one ask, answering `decision`.
    fn ask(
        &mut self,
        request: CodexInboundServerRequest,
        decision: oneshot::Sender<Result<CodexServerRequestDecision, DriverError>>,
    ) -> BoxFuture<'_, ()>;

    /// Withdraws the cards of asks a closed connection let go of.
    fn asks_withdrawn(&mut self, dropped: Vec<CodexForgottenRequest>) -> BoxFuture<'_, ()>;

    /// Admits a held conversation's frames as the session's own, or stops admitting them.
    fn held_thread(&mut self, thread_id: String, is_held: bool);

    /// Ends the live turn of a side question's copy that was let go.
    fn side_question_released(&mut self, thread_id: String);

    /// Runs one call on the session's record.
    fn call(&mut self, call: CodexSessionCall) -> BoxFuture<'_, ()>;

    /// Runs one of the driver's own calls on the session's record.
    fn lifecycle(&mut self, call: CodexLifecycleCall) -> BoxFuture<'_, ()>;

    /// Moves the session onto another account at its place among the frames.
    fn account_moved(&mut self, account_move: CodexAccountMove) -> BoxFuture<'_, ()>;

    /// Takes the completed responses one hand-over stated, each passed over where another source
    /// priced its request first, and prices the rest together; what the session cannot file is
    /// charged as its account's spend outside any session.
    fn exported_responses(&mut self, responses: Vec<CodexExportedResponse>) -> BoxFuture<'_, ()>;

    /// When timed work next comes due, `None` when none waits.
    fn next_deadline(&self) -> Option<Instant>;

    /// Does the timed work due at `now`.
    fn deadline_reached(&mut self, now: Instant) -> BoxFuture<'_, ()>;
}

/// A new queue for one conversation.
pub(crate) fn codex_session_inbound(
    target: impl Into<MoveTarget>,
) -> (CodexSessionInboundSender, CodexSessionInboundReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let depth = Arc::new(QueueDepth {
        items: AtomicUsize::new(0),
        next_mark: AtomicUsize::new(CODEX_SESSION_INBOUND_DEPTH_MARK),
    });
    (
        CodexSessionInboundSender {
            answer_echo: Arc::default(),
            agent_slots: None,
            target: target.into(),
            binding_hold: watch::Sender::new(0),
            sender,
            depth: Arc::clone(&depth),
        },
        CodexSessionInboundReceiver { receiver, depth },
    )
}

/// Drains `receiver` into `handler` through closure, each item and each deadline
/// awaited whole before the next.
pub(crate) async fn drain_codex_session_inbound(
    mut receiver: CodexSessionInboundReceiver,
    handler: &mut impl CodexSessionInboundHandler,
) {
    loop {
        let deadline = handler.next_deadline();
        // The deadline first, so timed work comes due on time during a burst of items.
        let item = tokio::select! {
            biased;
            () = sleep_until_due(deadline) => {
                handler.deadline_reached(Instant::now()).await;
                continue;
            }
            item = receiver.receiver.recv() => item,
        };
        let Some(item) = item else {
            return;
        };
        receiver.depth.items.fetch_sub(1, Ordering::Relaxed);
        match item {
            CodexSessionInbound::Frame(frame) => handler.frame(frame).await,
            CodexSessionInbound::Ask { request, decision } => {
                handler.ask(request, decision).await;
            }
            CodexSessionInbound::AsksWithdrawn { dropped } => {
                handler.asks_withdrawn(dropped).await;
            }
            CodexSessionInbound::HeldThread { thread_id, is_held } => {
                handler.held_thread(thread_id, is_held);
            }
            CodexSessionInbound::SideQuestionReleased { thread_id } => {
                handler.side_question_released(thread_id);
            }
            CodexSessionInbound::Call(call) => handler.call(call).await,
            CodexSessionInbound::Lifecycle(call) => {
                if matches!(&call, CodexLifecycleCall::LetGo { .. }) {
                    // A held conversation can keep its sender through teardown. Stop
                    // admission now and finish exports already queued behind the close.
                    receiver.receiver.close();
                }
                handler.lifecycle(call).await;
            }
            CodexSessionInbound::AccountMoved(account_move) => {
                handler.account_moved(account_move).await;
            }
            CodexSessionInbound::ExportedResponses(responses) => {
                handler.exported_responses(responses).await;
            }
        }
    }
}

impl CodexSessionInboundSender {
    /// A later successful move releases requests left waiting on a failed binding write.
    pub(crate) fn confirm_binding(&self, confirmed: bool) {
        self.binding_hold.send_replace(usize::from(!confirmed));
    }

    /// Use the login wait path for this conversation alone until its binding is consistent.
    pub(crate) fn held_binding(&self) -> Option<watch::Receiver<usize>> {
        let held = *self.binding_hold.borrow() != 0;
        held.then(|| self.binding_hold.subscribe())
    }

    /// Waits until a parked call can no longer return to this session.
    pub(crate) async fn closed(&self) {
        self.sender.closed().await;
    }

    /// The session the queue is for.
    pub(crate) fn session_id(&self) -> SessionId {
        self.target.session_id
    }

    /// Queues `item`; hands it back when the session's task has ended, so nothing reads it.
    pub(crate) fn push(&self, item: CodexSessionInbound) -> Result<(), Box<CodexSessionInbound>> {
        if let CodexSessionInbound::Frame(CodexNotification { method, params, .. }) = &item
            && method == ITEM_COMPLETED_METHOD
        {
            self.answer_echo.observe(params);
        }
        // Counted before the send, so the task's count of the item taken never comes first.
        let depth = self.depth.items.fetch_add(1, Ordering::Relaxed) + 1;
        if let Err(refused) = self.sender.send(item) {
            self.depth.items.fetch_sub(1, Ordering::Relaxed);
            return Err(Box::new(refused.0));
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
            tracing::warn!(
                session_id = %self.target.session_id,
                depth,
                "a Codex session's inbound queue is deep; its task is behind the service"
            );
        }
        Ok(())
    }

    /// An open conversation owns its queue. Its session id alone survives replacement.
    pub(crate) fn same_receiver(&self, other: &Self) -> bool {
        self.target == other.target && self.sender.same_channel(&other.sender)
    }
}

// Waits until `deadline`, or forever when there is none.
async fn sleep_until_due(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
