//! What each frame of a session's Codex threads becomes for the run engine: a turn's boundary and
//! end, its tool calls' rows (a command's end even after its turn ended or the session moved off
//! its conversation), the reply, reasoning and plan streamed as pieces, a command's live output and
//! the agent's check of it, a helper's own rows on its child run, the reviewer's flags and blocks,
//! the provider's notices, a change of the session's goal, a model switch with its sentence, the
//! live safety hold, and the tool boundary the run queue releases its held messages at. The
//! session's queue hands each frame over in arrival order and every delivery is dispatched and
//! awaited before the next, so rows land in frame order; what a frame tells the rest of the driver
//! comes back as its dispatch.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde_json::{Map, Value};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::events::RunStateChangeState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::turn::TurnTasksUpdate;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::delivery_dispatch::{DeliveryOrigin, dispatch_delivery};
use sidekicks_provider::driver::diagnostics::OnceReportedDiagnostics;
use sidekicks_provider::driver::record_reading::ReorderItemId;
use sidekicks_provider::driver::run_control::RunToolBoundary;
use sidekicks_provider::port::file_tool_write::FileToolWritePort;
use sidekicks_provider::port::file_tool_write::settle_queue::FileToolSettleQueue;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::question::ProviderQuestion;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::tool_traces::ToolTraces;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{InboundDelivery, InboundOutcome};
use sidekicks_provider::run::turn_end::ProviderTurnEnd;
use sidekicks_provider::terminal_emission_gate::TerminalEmissionGate;
use sidekicks_provider::thread_frame_router::ThreadFrameRoute;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    AUTO_APPROVAL_REVIEW_STRICT_REVIEW_REQUIRED_METHOD, ERROR_METHOD, GUARDIAN_WARNING_METHOD,
    HOOK_COMPLETED_METHOD, ITEM_AGENT_MESSAGE_DELTA_METHOD,
    ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD, ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD,
    ITEM_COMMAND_EXECUTION_OUTPUT_DELTA_METHOD, ITEM_COMMAND_EXECUTION_TERMINAL_INTERACTION_METHOD,
    ITEM_COMPLETED_METHOD, ITEM_PLAN_DELTA_METHOD, ITEM_REASONING_SUMMARY_PART_ADDED_METHOD,
    ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD, ITEM_REASONING_TEXT_DELTA_METHOD,
    ITEM_STARTED_METHOD, MODEL_SAFETY_BUFFERING_UPDATED_METHOD, THREAD_GOAL_CLEARED_METHOD,
    THREAD_GOAL_UPDATED_METHOD, TURN_COMPLETED_METHOD, TURN_PLAN_UPDATED_METHOD,
    TURN_STARTED_METHOD,
};
use crate::delivery::children::activity::HelperTurnEnd;
use crate::delivery::file_tool_writes::CODEX_FILE_CHANGE_CLAIM_BYTES_BUDGET;
use crate::delivery::rows::{CodexRowDelivery, CodexRowRun};
use crate::delivery::turn_readings::deliver_codex_plan_update;
use crate::run::routes::{CodexRunBinding, CodexRunRoutes};
use crate::run::stopped_helpers::CodexStoppedHelpers;
use crate::server_requests::CodexAskKind;
use crate::session::inbound::CodexNotification;
use crate::session::state::CodexSessionRecord;
use crate::transport::diagnostics::CodexTransportDiagnostic;
use crate::turn_evidence::CodexTurnStatus;

mod background;
mod goals;
mod items;
mod notices;
mod reviews;
pub(crate) mod turns;

/// What the rest of the Codex driver does for a frame, which the frame delivery cannot do itself.
pub(crate) trait CodexFrameEffects: Send + Sync {
    /// Settles the card of an ask Codex resolved or let go of itself, on the session's account.
    fn withdraw_ask(
        &self,
        session_id: SessionId,
        provider_account_id: &ProviderAccountId,
        request_id: &str,
        ask_kind: CodexAskKind,
    );

    /// Drops the corrections and lets go of the questions waiting on a turn that ended.
    fn forget_turn_asks(&self, session_id: SessionId, turn_id: &str);

    /// Receives each tool call of the session's own thread that ended while its turn runs.
    fn on_tool_boundary(&self, boundary: RunToolBoundary);

    /// Receives each turn of the session's own run that a pause stopped.
    fn on_turn_paused(&self, session_id: SessionId);

    /// Receives a plan Codex proposed on `run`, its whole `text`, from the plan item `item_id` of
    /// the turn `turn_id`.
    fn plan_proposed(&self, run: &CodexRowRun, text: &str, turn_id: &str, item_id: &str);

    /// Receives a question the agent asked without waiting, recorded open on the card with its
    /// run left running.
    fn question_asked(&self, question: ProviderQuestion);
}

/// What the frame delivery reads and acts through.
pub(crate) struct CodexFrameDeliveryDependencies {
    /// Pairs the daemon's message echoes with their replies.
    pub(crate) peer_messages: Arc<crate::session::peer_delivery::CodexPeerMessages>,
    /// The spoken conversation, if one is active on this thread.
    pub(crate) calls: Arc<crate::realtime::Calls>,
    /// The run engine, which opens each turn and counts its steps.
    pub(crate) engine: Arc<dyn RunHost>,
    /// The run engine's inbound dispatch, where every row and move goes.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
    /// The driver's run routes.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// The approval service's intake of the reviewer's blocks.
    pub(crate) reviewer_denials: Arc<PortRegistration<Arc<dyn ReviewerDenialPort>>>,
    /// The running commands of every session; absent, a command's output is dropped.
    pub(crate) command_output: Arc<PortRegistration<Arc<RunningCommandSets>>>,
    /// The compaction waits, each ended by its compaction item's end in the compaction's proven
    /// turn or, failing that, by Codex's refusal, that turn's end or a given-back turn's failure.
    pub(crate) pending_compactions: PendingCompactionRegistry,
    /// The helpers stopped alone, whose later turns are interrupted at their start.
    pub(crate) stopped_helpers: Arc<CodexStoppedHelpers>,
    /// What the rest of the driver does for a frame.
    pub(crate) effects: Arc<dyn CodexFrameEffects>,
    /// The accounts, whose credential generation a spent allowance is filed under.
    pub(crate) provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Codex's live pricing, which a reroute marks the model it moved to in use on.
    pub(crate) pricing: Arc<LivePricing>,
    /// Where each finished tool call's trace goes once registered.
    pub(crate) tool_traces: Arc<PortRegistration<Arc<dyn ToolTraces>>>,
    /// The chat versions' intake of each file change's writes; until it is registered, a chat's
    /// versions come from its workspace's watch alone.
    pub(crate) file_tool_writes: Arc<PortRegistration<Arc<dyn FileToolWritePort>>>,
    /// The shells Codex may start a command's line with, whose `-lc` wrapper a command's line is
    /// read without, on its start's row and on its ask.
    pub(crate) line_shells: Arc<[PathBuf]>,
}

/// A steer Codex took into a turn and echoed, landed where its turn has a number, for the queue to
/// be told of once the frames are delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexTakenMessage {
    /// An admitted native helper owns this echo independently of the lead's turns.
    pub(crate) helper: Option<RunId>,
    /// The queue item whose message Codex took.
    pub(crate) message_id: QueueItemId,
    /// The turn it went into.
    pub(crate) turn_id: String,
}

/// One `userPromptSubmit` hook handler's run on one prompt, whatever its status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexPromptHookRun {
    /// The turn the prompt was for, where the frame named one.
    pub(crate) turn_id: Option<String>,
    /// The handler's id, the same on every prompt it runs for.
    pub(crate) run_id: String,
    /// Whether the handler blocked the prompt.
    pub(crate) is_blocked: bool,
    /// Whether the handler stopped the turn.
    pub(crate) is_stopped: bool,
    /// A blocking or stopping handler's words, each entry in order, else its status message.
    pub(crate) words: Vec<String>,
}

/// A run the frame moved, and the state it moved into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexRunMove {
    /// The run.
    pub(crate) run_id: RunId,
    /// The state the move enters.
    pub(crate) to: RunStateChangeState,
}

/// A turn of the session's own conversation that ended, with its run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexTurnMove {
    /// The turn.
    pub(crate) turn_id: String,
    /// Its run.
    pub(crate) run_id: RunId,
    /// The original binding, even if another run now holds this session.
    pub(crate) binding_id: RuntimeBindingId,
    /// How the turn's run stood when the frame arrived.
    pub(crate) ending: CodexTurnEnding,
    /// The end to record separately when an interrupt, pause or retry owns the run's move.
    pub(crate) turn_end: Option<ProviderTurnEnd>,
}

/// What one frame told the rest of the driver.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CodexFrameDispatch {
    /// Child turns a completed item on the sender may settle.
    pub(crate) helper_endings: Vec<HelperTurnEnd>,
    /// A native message to a helper missing from this connection after a restart.
    pub(crate) helper_receipt: Option<Box<crate::delivery::children::later_runs::HelperReceipt>>,
    /// A tool finished on this conversation and turn. Its parallel calls may still be open.
    pub(crate) tool_finished: Option<(String, String)>,
    /// A context-window failure awaiting the cut on the session's task.
    pub(crate) window_cut: Option<Box<crate::delivery::failure_cause::CodexWindowCut>>,
    /// The steers Codex took into a turn.
    pub(crate) taken_messages: Vec<CodexTakenMessage>,
    /// The `userPromptSubmit` hook runs the frame reported.
    pub(crate) prompt_hook_runs: Vec<CodexPromptHookRun>,
    /// The runs the frame moved.
    pub(crate) run_moves: Vec<CodexRunMove>,
    /// The turns that ended.
    pub(crate) turns_ended: Vec<CodexTurnMove>,
    /// Each turn task list that changed, whole, in frame order.
    pub(crate) turn_tasks: Vec<TurnTasksUpdate>,
    /// The leads whose held continuation ended without carrying the person's answers, whose
    /// continue the queue gives back.
    pub(crate) continues_given_back: Vec<(RunId, RuntimeBindingId)>,
}

/// How a turn's run stands when one of its frames arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexTurnEnding {
    /// The turn runs on its run.
    Live,
    /// An interrupt took it from its run.
    Interrupted,
    /// A pause interrupted it.
    Paused,
    /// A faster-model retry stopped it.
    Retried,
}

/// The run one turn's frames belong to, with its binding and how the turn stands.
struct CodexTurnRun {
    run_id: RunId,
    binding: CodexRunBinding,
    ending: CodexTurnEnding,
}

/// The run an item frame's rows go on, with the turn it belongs to.
struct CodexItemRun {
    turn_id: String,
    row: CodexRowRun,
}

/// Turns every frame the routing keeps for a session into its deliveries, for every session of
/// one Codex driver.
pub(crate) struct CodexFrameDelivery {
    /// What the delivery reads and acts through.
    pub(crate) dependencies: CodexFrameDeliveryDependencies,
    /// The gate's run versions, counted for the whole driver so no two turns of a run share one.
    next_turn_epoch: AtomicU64,
    /// The diagnostics already logged, so a frame that keeps arriving is logged once.
    diagnostics: Mutex<OnceReportedDiagnostics>,
    /// The queue each file change's settles go to the chat versions' intake through, started at
    /// the first open, on the runtime the frames are delivered on.
    file_change_settles: OnceLock<FileToolSettleQueue>,
}

impl CodexFrameDelivery {
    /// The frame delivery over `dependencies`.
    pub(crate) fn new(dependencies: CodexFrameDeliveryDependencies) -> Self {
        Self {
            dependencies,
            next_turn_epoch: AtomicU64::new(1),
            diagnostics: Mutex::new(OnceReportedDiagnostics::default()),
            file_change_settles: OnceLock::new(),
        }
    }

    /// The queue each file change's settles go through, started at its first use.
    pub(crate) fn file_change_settles(&self) -> &FileToolSettleQueue {
        self.file_change_settles.get_or_init(|| {
            FileToolSettleQueue::start(
                Arc::clone(&self.dependencies.file_tool_writes),
                CODEX_FILE_CHANGE_CLAIM_BYTES_BUDGET,
                |_| {},
            )
        })
    }

    /// The run engine the delivery opens turns on, which a resume also writes turn ends through.
    pub(crate) fn engine(&self) -> &Arc<dyn RunHost> {
        &self.dependencies.engine
    }

    /// Delivers one frame the routing kept for the session `record` holds, with the router's
    /// `route` for it, while the turn bookkeeping still holds the turn's route; `gate` is the
    /// session's terminal gate, which outlives its records. Never fails: each delivery's failure
    /// is reported where it happens.
    pub(crate) async fn deliver(
        &self,
        record: &mut CodexSessionRecord,
        gate: &mut TerminalEmissionGate,
        frame: &CodexNotification,
        route: ThreadFrameRoute,
    ) -> CodexFrameDispatch {
        let method = frame.method.as_str();
        // Only public summary deltas carry reasoning for display. Each names its own part.
        if matches!(
            method,
            ITEM_REASONING_TEXT_DELTA_METHOD | ITEM_REASONING_SUMMARY_PART_ADDED_METHOD
        ) {
            return CodexFrameDispatch::default();
        }
        let params = &frame.params;
        // A frame whose params are no object reads as one with no members, as each reader skips
        // what it lacks.
        let mut members: Map<String, Value> =
            serde_json::from_str(params.get()).unwrap_or_default();
        if let Some(proxy) =
            record.mcp_proxy_for_thread(read_non_empty_string(&members, "threadId"))
        {
            for key in ["item", "action"] {
                if let Some(item) = members.get_mut(key).and_then(Value::as_object_mut)
                    && item.get("type").and_then(Value::as_str)
                        == Some(crate::app_server_protocol::MCP_TOOL_CALL_ITEM_TYPE)
                {
                    proxy.restore_server(item, "server");
                }
            }
            proxy.observe_item(method, &members);
        }
        let mut dispatch = CodexFrameDispatch::default();
        self.dependencies
            .calls
            .deliver(record, method, &members)
            .await;
        if self.take_compaction_frame(record, method, &members).await {
            return dispatch;
        }
        match method {
            TURN_STARTED_METHOD => {
                self.deliver_turn_started(record, &members).await;
            }
            TURN_COMPLETED_METHOD => {
                let frame = turns::TurnCompletedFrame {
                    usage: frame.usage.as_deref(),
                    params: params.get(),
                    members: &members,
                    route,
                };
                self.deliver_turn_completed(record, gate, frame, &mut dispatch)
                    .await;
            }
            ITEM_STARTED_METHOD => {
                self.deliver_item_started(record, &members, &mut dispatch)
                    .await;
            }
            ITEM_COMPLETED_METHOD => {
                self.deliver_item_completed(record, &members, &mut dispatch)
                    .await;
                dispatch.helper_endings = HelperTurnEnd::candidates(record, &members);
            }
            ITEM_AGENT_MESSAGE_DELTA_METHOD
            | ITEM_PLAN_DELTA_METHOD
            | ITEM_REASONING_SUMMARY_TEXT_DELTA_METHOD => {
                self.deliver_prose_delta(record, method, &members).await;
            }
            ITEM_COMMAND_EXECUTION_OUTPUT_DELTA_METHOD => {
                self.deliver_command_output(record, &members);
            }
            ITEM_COMMAND_EXECUTION_TERMINAL_INTERACTION_METHOD => {
                self.deliver_command_check(record, &members);
            }
            ERROR_METHOD => {
                self.deliver_turn_error(record, &members, frame.usage.clone())
                    .await;
            }
            GUARDIAN_WARNING_METHOD
            | ITEM_AUTO_APPROVAL_REVIEW_STARTED_METHOD
            | ITEM_AUTO_APPROVAL_REVIEW_COMPLETED_METHOD
            | AUTO_APPROVAL_REVIEW_STRICT_REVIEW_REQUIRED_METHOD => {
                self.deliver_reviewer_frame(record, method, &members).await;
            }
            HOOK_COMPLETED_METHOD
                if read_non_empty_string(&members, "threadId")
                    == Some(record.thread_id.as_str()) =>
            {
                turns::read_prompt_hook_run(&members, &mut dispatch);
            }
            TURN_PLAN_UPDATED_METHOD => deliver_codex_plan_update(record, &members, &mut dispatch),
            MODEL_SAFETY_BUFFERING_UPDATED_METHOD => {
                self.deliver_safety_buffering(record, &members).await;
            }
            THREAD_GOAL_UPDATED_METHOD | THREAD_GOAL_CLEARED_METHOD => {
                self.deliver_goal(record, method, &members).await;
            }
            _ => self.deliver_notice(record, method, &members).await,
        }
        dispatch
    }

    /// Sends the streamed pieces whose interval has passed by `now` and the tool rows whose wait
    /// for their start ran out, for the session's one timer at `record.delivery.next_deadline()`.
    pub(crate) async fn deliver_due(
        &self,
        record: &mut CodexSessionRecord,
        now: tokio::time::Instant,
    ) {
        let pieces = record.delivery.streamed_text.due(now);
        for piece in pieces {
            self.admit_prose_piece(record, &piece.key, piece.text).await;
        }
        let expired = record.delivery.reorder_buffer.flush_expired(now);
        self.send_rows(record, expired).await;
        let reviews = record.delivery.pending_reviews.flush_expired(now);
        self.release_reviews(record, reviews).await;
    }

    pub(super) fn lock_diagnostics(&self) -> MutexGuard<'_, OnceReportedDiagnostics> {
        lock(&self.diagnostics)
    }

    /// Hands one delivery to the run engine, reporting its failure; `None` when it failed.
    pub(crate) async fn send(
        &self,
        record: &CodexSessionRecord,
        delivery: InboundDelivery<'_>,
        method: &str,
    ) -> Option<InboundOutcome> {
        let origin = DeliveryOrigin {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: Some(record.provider_account_id.clone()),
            raw_wire_type: Some(method),
        };
        // Boxed per delivery, so the engine's dispatch never sits inside every frame's future.
        Box::pin(dispatch_delivery(
            &*self.dependencies.dispatch,
            origin,
            delivery,
        ))
        .await
    }

    // The next run version of the session's terminal gate.
    fn mint_turn_epoch(&self) -> u64 {
        self.next_turn_epoch.fetch_add(1, Ordering::Relaxed)
    }

    // Sends one row, keeping the event and run of a tool call's start, which a reviewer flag and
    // block point at.
    async fn send_row(
        &self,
        record: &mut CodexSessionRecord,
        mut row: CodexRowDelivery,
    ) -> Option<FreeFormText<EVENT_FIELD_MAX_LEN>> {
        let held = self.background_row(record, &mut row);
        let opening = row.invocation().and_then(|activity| {
            let id = activity.tool_call_id.as_ref()?.as_str().to_owned();
            Some((
                id,
                activity.run_id,
                row.binding_id.clone(),
                row.operation.as_ref()?.item.server.clone(),
            ))
        });
        let CodexRowDelivery {
            binding_id,
            operation,
            row,
            body,
            method,
        } = row;
        let posted = self
            .send(
                record,
                row.into_inbound(binding_id, operation.as_ref(), body),
                method,
            )
            .await;
        if let Some((task, call)) = held {
            if posted.is_some() {
                self.follow_task(record, task, call);
            } else {
                // Without the handoff, a closing row cannot identify its opening on replay.
                // Keep a durable task's claim in flight for receipt recovery.
                self.dependencies
                    .run_routes
                    .background_tasks
                    .finish_reporting(&task.id, false);
            }
        }
        let event_id = posted.and_then(|outcome| outcome.event_id().cloned());
        if let Some((id, run_id, binding_id, server)) = opening
            && let Some(event_id) = &event_id
            && let Some(call) =
                record
                    .delivery
                    .tool_opening(&id, run_id, &binding_id, server.as_deref())
        {
            call.event_id = Some(event_id.clone());
            let reviews = record
                .delivery
                .pending_reviews
                .release_held_completions_for(&ReorderItemId::new(run_id, id));
            self.release_reviews(record, reviews).await;
        }
        event_id
    }

    /// Sends a run's pending completions while its route and original tool openings still exist.
    pub(super) async fn flush_run_rows(&self, record: &mut CodexSessionRecord, run_id: RunId) {
        let held = record
            .delivery
            .reorder_buffer
            .flush_run(run_id, tokio::time::Instant::now());
        self.send_rows(record, held).await;
        let reviews = record
            .delivery
            .pending_reviews
            .flush_run(run_id, tokio::time::Instant::now());
        self.release_reviews(record, reviews).await;
    }

    async fn send_rows(&self, record: &mut CodexSessionRecord, rows: Vec<CodexRowDelivery>) {
        for row in rows {
            self.send_row(record, row).await;
        }
    }

    // A live turn's run, else the run an interrupt, a pause or a retry took the turn from, whose
    // last frames still belong to it; `None` when no run holds it or its run ended.
    fn turn_run_for(&self, record: &CodexSessionRecord, turn_id: &str) -> Option<CodexTurnRun> {
        let (run_id, ending) = find_turn_run_id(record, turn_id)?;
        let binding = self.dependencies.run_routes.binding_for(run_id)?;
        Some(CodexTurnRun {
            run_id,
            binding,
            ending,
        })
    }

    /// The run holding the turn `turn_id`, as rows name it; `None` when no run holds it.
    pub(crate) fn turn_row_run(
        &self,
        record: &CodexSessionRecord,
        turn_id: &str,
    ) -> Option<CodexRowRun> {
        Some(self.turn_run_for(record, turn_id)?.row_run())
    }

    // The run a turn-scoped frame of the session's own thread belongs to, as rows name it.
    fn row_run_for(
        &self,
        record: &CodexSessionRecord,
        members: &Map<String, Value>,
        method: &str,
    ) -> Option<CodexItemRun> {
        if read_non_empty_string(members, "threadId") != Some(record.thread_id.as_str()) {
            return None;
        }
        let turn_id = read_non_empty_string(members, "turnId");
        let Some((turn_id, turn_run)) =
            turn_id.and_then(|turn_id| Some((turn_id, self.turn_run_for(record, turn_id)?)))
        else {
            report_unattributed(record, method, turn_id);
            return None;
        };
        Some(CodexItemRun {
            turn_id: turn_id.to_owned(),
            row: turn_run.row_run(),
        })
    }
}

impl CodexTurnRun {
    fn row_run(&self) -> CodexRowRun {
        CodexRowRun {
            session_id: self.binding.session_id,
            run_id: self.run_id,
            agent_id: self.binding.agent_id,
            binding_id: self.binding.binding_id.clone(),
        }
    }
}

/// The run holding the turn `turn_id` and how: its live run, else the run an interrupt, a pause or
/// a retry took the turn from, whose last frames still belong to it; `None` when no run holds it.
/// A pause marks its turn before its interrupt goes and the mark leaves only once the turn's end
/// was applied, so a marked turn reads paused even while it is still live, its end read by its
/// status as `read_turn_ending` says.
pub(crate) fn find_turn_run_id(
    record: &CodexSessionRecord,
    turn_id: &str,
) -> Option<(RunId, CodexTurnEnding)> {
    let is_pausing = record
        .paused_run_id_by_interrupted_turn_id
        .contains_key(turn_id);
    record
        .active_turn_run(turn_id)
        .filter(|_| !is_pausing)
        .map(|run_id| (run_id, CodexTurnEnding::Live))
        .or_else(|| {
            record
                .interrupted_turn_run(turn_id)
                .map(|run_id| (run_id, CodexTurnEnding::Interrupted))
        })
        .or_else(|| {
            record
                .paused_run_id_by_interrupted_turn_id
                .get(turn_id)
                .map(|run_id| (*run_id, CodexTurnEnding::Paused))
        })
        .or_else(|| {
            record
                .delivery
                .retried_run_id_by_turn_id
                .get(turn_id)
                .map(|run_id| (*run_id, CodexTurnEnding::Retried))
        })
}

// How the turn `turn_id`, which `find_turn_run_id` found standing `ending`, ended, by the status
// its `turn/completed` reports. The daemon marks a turn before its interrupt goes, so a marked
// turn that ends `interrupted` is the daemon's stop, never Codex's own: paused under a pause's
// mark, else interrupted. A pause-marked turn that failed by itself ends as a live turn does, so
// its failure surfaces, and so does one ending with a status Codex does not send; one that
// completed by itself is the step that landed, so it reads paused.
fn read_turn_ending(
    record: &CodexSessionRecord,
    turn_id: &str,
    ending: CodexTurnEnding,
    status: Option<CodexTurnStatus>,
) -> CodexTurnEnding {
    match (ending, status) {
        (CodexTurnEnding::Paused, Some(CodexTurnStatus::Failed) | None) => CodexTurnEnding::Live,
        (CodexTurnEnding::Live, Some(CodexTurnStatus::Interrupted))
            if record.interrupting_turn_ids.contains(turn_id) =>
        {
            CodexTurnEnding::Interrupted
        }
        (ending, _) => ending,
    }
}

/// Reports a frame whose run no live route, interrupt or starting turn names, but for one of a
/// turn the person's compaction holds, which no run takes.
fn report_unattributed(record: &CodexSessionRecord, method: &str, turn_id: Option<&str>) {
    if turn_id.is_some_and(|turn_id| record.delivery.is_turn_taken_by_compaction(turn_id)) {
        return;
    }
    CodexTransportDiagnostic::UnattributedTurnFrame {
        method: method.to_owned(),
        turn_id: turn_id.map(str::to_owned),
    }
    .report();
}
