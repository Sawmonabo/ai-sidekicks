//! What one Codex session's deliveries remember between frames: each turn's run epoch for the
//! session's terminal gate, the turn its run opened and the messages it opened on, the runs whose
//! turn is starting, a turn's last error, the reviewer's and the reroute's pending halves, the
//! helpers' child runs and the waits on them, the person's compaction and the compaction item open,
//! the prose being streamed, and the reorder buffer rows pass.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::event::declared_variants::ToolActivityPayload;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_provider::driver::record_reading::{ReorderItemId, WrittenItems};
use sidekicks_provider::driver::reorder_buffer::NormalizedEventReorderBuffer;
use sidekicks_provider::driver::streamed_text::StreamedText;
use sidekicks_provider::port::reviewer_denial::ProviderReviewerDenial;
use sidekicks_provider::port::running_command_publisher::CommandStart;
use sidekicks_provider::run::state_entry::StructuredRunOutput;
use sidekicks_provider::run::turn_end::StartedTurn;

use crate::DESCRIPTOR;
use crate::compaction::item::{ChildContexts, CodexCompactionItem, CompactionOccurrences};
use crate::compaction::turn::CodexCompaction;
use crate::delivery::children::background::CodexHelperWaits;
use crate::delivery::file_tool_writes::CodexOpenFileChanges;
use crate::delivery::patches::CodexFileChange;
use crate::delivery::rows::{CodexProseRowType, CodexRowDelivery, CodexRowRun, OpeningAction};
use crate::delivery::turn_readings::CodexTurnReadings;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::CodexMultiAgentVersion;

/// How many tool rows may wait for their start at once. Codex sends an item's start before its end
/// on one ordered connection, so a held completion is a fault, reported when flushed.
const REORDER_MAX_BUFFERED_EVENTS: usize = 64;

/// How long a tool row waits for its start.
const REORDER_PAIRING_TIMEOUT: Duration = Duration::from_secs(5);

/// How many reviews a session remembers by id, oldest dropped first, so a repeat is dropped.
const CODEX_SEEN_REVIEW_MEMORY: usize = 64;

/// A turn's last error that Codex will not retry, which the turn's failure carries.
#[derive(Clone, Debug)]
pub(crate) struct CodexTurnErrorReading {
    /// The payer's limit on this error, before a later completion can see a different account.
    pub(crate) usage: crate::usage_limit_signal::CodexFailureLimit,
    /// Codex's message, empty when it sent none.
    pub(crate) message: String,
    /// Codex's typed reason: a string arm, or the object arm's one key.
    pub(crate) error_kind: Option<String>,
}

/// A helper-spawning tool call in flight on a thread, with the run that made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSpawnCall {
    /// The call's item id.
    pub(crate) tool_call_id: String,
    /// The run that made it.
    pub(crate) run: CodexRowRun,
}

/// A message one conversation sent a resting helper, `followup_task` or `send_message`, read off
/// its `interacted` item before the helper's next turn started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHelperMessage {
    /// The message call's item id; `None` for the lead's run, standing in before the message is
    /// read.
    pub(crate) tool_call_id: Option<String>,
    /// The conversation that sent it.
    pub(crate) sender_thread_id: String,
    /// The run live on that conversation, which carries the helper's next own run.
    pub(crate) carrier: CodexRowRun,
}

/// A helper's child run once the run engine started it, or refused and ended it: its own id, the
/// run it was started beneath, and the event of its `subagent.started` row, `None` when that row
/// was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexBoundChildRun {
    /// The open turn when this helper has a cap.
    pub(crate) turn_number: Option<sidekicks_contracts::wire::integer::SafeInt<1>>,
    /// The child run.
    pub(crate) child_run_id: RunId,
    /// The run it was started beneath.
    pub(crate) parent_run_id: RunId,
    /// The event of its `subagent.started` row.
    pub(crate) start_row_event_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

/// The child owns its admission through its final notifications. Other tasks can
/// observe that lifetime but cannot extend it into the helper's next run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HelperAdmission {
    /// An admitted child can outlive its parent's binding. Keep that cursor
    /// through the child's final lifecycle delivery, independently of hooks.
    pub(crate) delivery: Option<Arc<()>>,
    /// The run accepted by the engine.
    pub(crate) run_id: RunId,
    lifetime: Arc<()>,
}

impl HelperAdmission {
    /// Start a distinct admission even if the provider reuses a thread.
    pub(crate) fn new(run_id: RunId) -> Self {
        Self {
            run_id,
            delivery: None,
            lifetime: Arc::new(()),
        }
    }

    /// A check on this admission for a route or a queued hook.
    pub(crate) fn lifetime(&self) -> McpBindingLifetime {
        McpBindingLifetime::new(&self.lifetime)
    }
}

/// A helper Codex started, as its child run, and the spawn call and binding it came from.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CodexChildRun {
    /// The tool table inherited at spawn. Reattaching a thread alone proves no table.
    pub(crate) mcp_generation: Option<McpBindingLifetime>,
    /// The admitted run, kept while resting for its final hooks. A refused run can still
    /// absorb frames through `bound` but never authorizes handlers.
    pub(crate) admission: Option<HelperAdmission>,
    /// The observed turn to bind when a start or reattachment opens this helper.
    pub(crate) hook_turn_id: Option<String>,
    /// Role named by the provider. Only this role's hooks may answer the helper.
    pub(crate) role: Option<String>,
    /// The saved helper's model rounds per turn, retained across sends.
    pub(crate) turn_cap: Option<sidekicks_contracts::wire::integer::SafeInt<1>>,
    /// The child run once started, or refused and ended; `None` when its start was absorbed, so no
    /// run owns the helper's rows.
    pub(crate) bound: Option<CodexBoundChildRun>,
    /// The agent whose run the helper works for.
    pub(crate) agent_id: AgentId,
    /// The binding the helper's deliveries go on.
    pub(crate) binding_id: RuntimeBindingId,
    /// Codex's id for the helper.
    pub(crate) subagent_id: SubagentId,
    /// The tool call that spawned it, where one did.
    pub(crate) parent_tool_call_id: Option<String>,
    /// The conversation that spawned it, whose wait waits on it.
    pub(crate) parent_thread_id: String,
    /// The multi-agent version that spawned it.
    pub(crate) multi_agent_version: CodexMultiAgentVersion,
}

/// A command whose row is open, kept past its turn's end, since a command can outlive its turn.
#[derive(Clone)]
pub(crate) struct CodexRunningCommand {
    /// The conversation it runs in, which may be one the session has since moved off.
    pub(crate) thread_id: String,
    /// The turn that started it, whose end moves it to the background if the agent never checked
    /// its output.
    pub(crate) turn_id: String,
    /// The original command, including whether the agent has stopped waiting for it.
    pub(crate) start: Option<CommandStart>,
    /// The service that admitted the command, even after the lead moved.
    pub(crate) service: Weak<CodexService>,
    /// The run and binding its row went out on.
    pub(crate) row: CodexRowRun,
    /// When it started, in Unix milliseconds.
    pub(crate) started_at_ms: u64,
    /// Codex's own id for its process, which a stop of its background terminal names.
    pub(crate) terminal_process_id: Option<String>,
}

/// A helper and its lead may reuse both turn and item IDs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CodexProseKey {
    /// Native conversation that owns the turn.
    pub(crate) thread: String,
    /// Turn within that conversation.
    pub(crate) turn: String,
    /// Run and provider item being written.
    pub(crate) item: ReorderItemId,
}

impl CodexProseKey {
    /// The native item within the owning run and turn.
    pub(crate) fn new(thread: &str, turn: &str, run: RunId, item: &str) -> Self {
        Self {
            thread: thread.to_owned(),
            turn: turn.to_owned(),
            item: ReorderItemId::new(run, item),
        }
    }
}

/// An item whose prose is being streamed: the run its pieces go on and the row each is written as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexStreamedProse {
    /// The run.
    pub(crate) run: CodexRowRun,
    /// The row type.
    pub(crate) row_type: CodexProseRowType,
    /// The frame that opened it.
    pub(crate) method: &'static str,
    /// Last nonempty summary part, independent of empty boundary frames.
    pub(crate) summary_index: Option<u64>,
}

/// A turn's requested output and any messages it took at its start, in send order.
#[derive(Clone)]
pub(crate) struct CodexTurnOpening {
    /// The opening's hook decision, even if this turn ends before acknowledgement.
    pub(crate) notes: crate::run::start::CodexOpeningNotes,
    /// The tier this request sends for this turn alone, including before acknowledgement.
    pub(crate) output_speed_for_turn: Option<String>,
    /// The queue item opening the turn, absent on a continuation with no queued messages.
    pub(crate) opening: Option<QueueItemId>,
    /// The queue items of the start's later messages.
    pub(crate) later: Vec<QueueItemId>,
    /// Whether the opening asked for a JSON answer, even before the start was acknowledged.
    pub(crate) expects_structured_output: bool,
    /// The latest final answer on this turn, excluding commentary and other threads.
    pub(crate) structured_output: Option<StructuredRunOutput>,
}

/// A run whose `turn/start` is on the wire, including any queued messages and output request.
#[derive(Clone)]
pub(crate) struct CodexStartingTurn {
    /// The run.
    pub(crate) run_id: RunId,
    /// The queued messages or structured answer the turn is responsible for, if either.
    pub(crate) opening: Option<CodexTurnOpening>,
}

/// A tool item stays with its issuing run through a review or a deferred completion.
pub(super) struct CodexToolOpening {
    thread_id: String,
    turn_id: String,
    /// The run and binding that opened this call.
    pub(super) run: CodexRowRun,
    /// What the opening already reported before the result became available.
    pub(super) action: Option<OpeningAction>,
    /// The event a reviewer flag points to, once the start is stored.
    pub(super) event_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// Native server identity, including the app's own server, independent of display.
    server: Option<String>,
    /// Only MCP items can return a task handle. The body stays on the event.
    pub(super) activity: Option<Box<ToolActivityPayload>>,
}

impl CodexToolOpening {
    fn position(
        openings: &[Self],
        run_id: RunId,
        binding_id: &RuntimeBindingId,
        server: Option<&str>,
    ) -> Option<usize> {
        openings
            .iter()
            .position(|call| call.matches(run_id, binding_id) && call.server.as_deref() == server)
    }

    fn matches(&self, run_id: RunId, binding_id: &RuntimeBindingId) -> bool {
        self.run.run_id == run_id && self.run.binding_id == *binding_id
    }
}

/// One session's delivery memory; replaced with the session record on every establishment.
pub(crate) struct CodexDeliveryMemory {
    /// Each routed turn's epoch, the gate's run version; it leaves with the turn's terminal.
    pub(crate) turn_epoch_by_turn_id: HashMap<String, u64>,
    /// Each turn the run engine opened, with its number and the event that started it, which a
    /// flag about the whole turn points at. Each leaves with its turn's terminal.
    pub(crate) started_turn_by_turn_id: HashMap<String, StartedTurn>,
    /// Runs whose `turn/start` is on the wire, oldest first: Codex accepts them in send order.
    pub(crate) starting_turns: VecDeque<CodexStartingTurn>,
    /// The messages each turn a `turn/start` started opened on, by turn id, carried from the start
    /// whichever of Codex's answer and `turn/started` came first; each leaves with its turn's
    /// terminal.
    pub(crate) turn_opening_by_turn_id: HashMap<String, CodexTurnOpening>,
    /// The last error per turn Codex will not retry, by turn id.
    pub(crate) final_error_by_turn_id: HashMap<String, CodexTurnErrorReading>,
    /// The words of each config warning the session was told, which Codex sends its conversation
    /// again as a `warning` that posts nothing a second time.
    pub(crate) config_warning_summaries: HashSet<String>,
    /// Turns Codex retried after an error, so a final error on one means its retries ran out.
    pub(crate) retried_turn_ids: HashSet<String>,
    /// Runs whose turn a faster-model retry stopped, by that turn's id: its end is the retry's,
    /// never the run's, and the run's binding stays for the turn the retry sends.
    pub(crate) retried_run_id_by_turn_id: HashMap<String, RunId>,
    // A lead and a helper can use the same item id on distinct runs.
    tool_openings: HashMap<String, Vec<CodexToolOpening>>,
    /// Turns whose reply has started, by turn id; each leaves with its turn's terminal.
    pub(crate) reply_started_turn_ids: HashSet<String>,
    /// A reviewer warning waiting for the next review on its thread, by thread id.
    pub(crate) guardian_warning_by_thread_id: HashMap<String, String>,
    /// The reviews already handled, oldest first and at most 64, so a repeat is dropped.
    seen_review_ids: VecDeque<(String, String)>,
    /// Reviews waiting for the same session queue to write their call's opening.
    pub(super) pending_reviews: NormalizedEventReorderBuffer<ProviderReviewerDenial>,
    /// A reroute row waiting for its sentence, by thread id.
    pub(crate) pending_reroute_by_thread_id: HashMap<String, CodexRowDelivery>,
    /// Helpers' child runs, by the helper's thread id.
    pub(crate) child_run_by_thread_id: HashMap<String, CodexChildRun>,
    /// Latest settings of each registered helper, retained between its runs.
    pub(crate) helper_settings: HashMap<String, crate::delivery::children::CodexHelperSettings>,
    /// Helpers whose own run ended, by the helper's thread id, kept for the session's life so a
    /// later message opens a new own run on each; it leaves as that run starts.
    pub(crate) resting_helper_by_thread_id: HashMap<String, CodexChildRun>,
    /// The newest message sent each resting helper, by the helper's thread id; it leaves as the
    /// helper's next own run starts.
    pub(crate) helper_message_by_thread_id: HashMap<String, CodexHelperMessage>,
    /// Helpers whose new own run started under the lead's run before the message that carries it
    /// was read, owed one move under that message's run; each leaves with that move.
    pub(crate) uncarried_helper_thread_ids: HashSet<String>,
    /// Resting helpers whose next turn started with neither its message read nor one live lead
    /// run, so its own run opens once that message is read; each leaves with that run or its turn.
    pub(crate) waiting_helper_thread_ids: HashSet<String>,
    /// The waits open on each conversation and the helpers moved out of them.
    pub(crate) helper_waits: CodexHelperWaits,
    /// Each helper-spawning tool call in flight, by its thread; oldest first.
    pub(crate) spawn_calls_by_thread_id: HashMap<String, Vec<CodexSpawnCall>>,
    /// Item starts in Unix milliseconds by conversation, turn and item.
    pub(super) item_starts: HashMap<(String, String), HashMap<ReorderItemId, u64>>,
    /// Each command whose row is open, by item id; it leaves on the command's own end.
    pub(crate) running_command_by_item_id: HashMap<String, CodexRunningCommand>,
    /// The files each change item in flight touches, by item id, which its approval names; each
    /// leaves with its item's end or its turn's terminal.
    pub(crate) changes_by_item_id: HashMap<String, CodexFileChange>,
    /// The calls each change item in flight opened on the chat versions' intake, by item id; each
    /// leaves settled with its item's end, its turn's terminal, the process's end or the close.
    pub(crate) open_file_changes_by_item_id: HashMap<String, CodexOpenFileChanges>,
    /// The turn Codex started by itself whose run is opening, or is owed its opening at the next
    /// frame once Codex refused the person's compaction that held it; `None` when none opens.
    pub(crate) self_started_turn_opening: Option<String>,
    /// Turns Codex started by itself whose run did not open: no run takes them.
    pub(crate) unowned_turn_ids: HashSet<String>,
    /// Every turn Codex started by itself, until its terminal: a turn sent while one whose run
    /// opened still runs would fold into it.
    pub(crate) self_started_turn_ids: HashSet<String>,
    /// Each live safety hold and the model Codex offered, if any. Clearing the hold also
    /// withdraws the offer, even while the turn itself is still live.
    pub(crate) safety_hold_run_by_turn_id: HashMap<String, (CodexRowRun, Option<ProviderToken>)>,
    /// Each turn's output tokens and task list.
    pub(crate) turn_readings: CodexTurnReadings,
    /// Turns whose safety hold was released, never held again.
    pub(crate) spent_safety_hold_turn_ids: HashSet<String>,
    /// Rows the restart comparison wrote, consumed once the router identifies their run.
    written_items: WrittenItems,
    /// The tool rows waiting for their start.
    pub(crate) reorder_buffer: NormalizedEventReorderBuffer<CodexRowDelivery>,
    /// The replies, reasoning and plans being streamed, sent as stored pieces.
    pub(crate) streamed_text: StreamedText<CodexProseKey>,
    /// What each streamed item's pieces go out as.
    pub(crate) streamed_prose: HashMap<CodexProseKey, CodexStreamedProse>,
    /// The person's compaction, from its request to its turn's end; it leaves with that turn.
    pub(crate) compaction: Option<CodexCompaction>,
    /// The compaction item open on the session's own conversation; it leaves with its completion
    /// or its turn's terminal.
    pub(crate) compaction_item: Option<CodexCompactionItem>,
    /// Independent readings and compactions of each native helper.
    pub(crate) child_contexts: ChildContexts,
    /// The common live and history boundary ordinals, isolated by conversation.
    pub(crate) compaction_occurrences: CompactionOccurrences,
}

/// The `message` of an error object Codex sent, as written; `None` where it carries none as text.
pub(crate) fn read_codex_error_message(error: Option<&Value>) -> Option<&str> {
    error?.get("message")?.as_str()
}

/// Codex's typed reason for an error: a string arm, the object arm's one key, or `None`.
pub(crate) fn read_codex_error_kind(error: Option<&Value>) -> Option<String> {
    match error?.get("codexErrorInfo")? {
        Value::String(kind) => Some(kind.clone()),
        Value::Object(info) if info.len() == 1 => info.keys().next().cloned(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            None
        }
    }
}

/// A final HTTP authentication refusal on a Responses request. The separate
/// `unauthorized` arm describes a failed token refresh.
pub(crate) fn is_codex_http_unauthorized(error: Option<&Value>) -> bool {
    let Some(kind) = read_codex_error_kind(error) else {
        return false;
    };
    matches!(
        kind.as_str(),
        "httpConnectionFailed"
            | "responseStreamConnectionFailed"
            | "responseStreamDisconnected"
            | "responseTooManyFailedAttempts"
    ) && error
        .and_then(|error| error.get("codexErrorInfo"))
        .and_then(|info| info.get(kind.as_str()))
        .and_then(|details| details.get("httpStatusCode"))
        .and_then(Value::as_u64)
        == Some(401)
}

impl CodexDeliveryMemory {
    /// A fresh delivery memory for one session record.
    pub(crate) fn new() -> Self {
        Self {
            turn_epoch_by_turn_id: HashMap::new(),
            started_turn_by_turn_id: HashMap::new(),
            starting_turns: VecDeque::new(),
            turn_opening_by_turn_id: HashMap::new(),
            final_error_by_turn_id: HashMap::new(),
            config_warning_summaries: HashSet::new(),
            retried_turn_ids: HashSet::new(),
            retried_run_id_by_turn_id: HashMap::new(),
            tool_openings: HashMap::new(),
            reply_started_turn_ids: HashSet::new(),
            guardian_warning_by_thread_id: HashMap::new(),
            seen_review_ids: VecDeque::new(),
            pending_reviews: NormalizedEventReorderBuffer::new(
                DESCRIPTOR.provider_id(),
                REORDER_MAX_BUFFERED_EVENTS,
                REORDER_PAIRING_TIMEOUT,
            ),
            pending_reroute_by_thread_id: HashMap::new(),
            child_run_by_thread_id: HashMap::new(),
            helper_settings: HashMap::new(),
            resting_helper_by_thread_id: HashMap::new(),
            helper_message_by_thread_id: HashMap::new(),
            uncarried_helper_thread_ids: HashSet::new(),
            waiting_helper_thread_ids: HashSet::new(),
            helper_waits: CodexHelperWaits::default(),
            spawn_calls_by_thread_id: HashMap::new(),
            item_starts: HashMap::new(),
            running_command_by_item_id: HashMap::new(),
            changes_by_item_id: HashMap::new(),
            open_file_changes_by_item_id: HashMap::new(),
            self_started_turn_opening: None,
            unowned_turn_ids: HashSet::new(),
            self_started_turn_ids: HashSet::new(),
            safety_hold_run_by_turn_id: HashMap::new(),
            turn_readings: CodexTurnReadings::default(),
            spent_safety_hold_turn_ids: HashSet::new(),
            written_items: WrittenItems::default(),
            reorder_buffer: NormalizedEventReorderBuffer::new(
                DESCRIPTOR.provider_id(),
                REORDER_MAX_BUFFERED_EVENTS,
                REORDER_PAIRING_TIMEOUT,
            ),
            streamed_text: StreamedText::default(),
            streamed_prose: HashMap::new(),
            compaction: None,
            compaction_item: None,
            child_contexts: ChildContexts::default(),
            compaction_occurrences: CompactionOccurrences::default(),
        }
    }

    /// Only an invocation without an end needs the next live completion to pair.
    pub(crate) fn restore_written_items(&mut self, written: WrittenItems) {
        for (id, rows) in &written.rows {
            if rows.contains(&SessionEventType::AgentToolCallInvoked) {
                if rows.contains(&SessionEventType::AgentToolCallCompleted)
                    || rows.contains(&SessionEventType::AgentToolCallFailed)
                {
                    self.reorder_buffer.forget_initiation(id);
                } else {
                    self.reorder_buffer.mark_initiation_seen(id.clone());
                }
            }
        }
        self.written_items = written;
    }

    /// Start at the end of known history, allowing the held completions to
    /// overlap the freshly imported suffix but never the durable prefix.
    pub(crate) fn prior_compactions(&self, run_id: RunId, turn_id: &str, held: usize) -> usize {
        let prior = &self.written_items.prior_compactions;
        let mut ordinal = 0;
        let mut prefix = 0;
        while ordinal < prior.len() + self.written_items.rows.len() {
            let key = crate::session::history::record::compaction_occurrence(turn_id, ordinal);
            if prior.contains(&(run_id, key.as_str().to_owned())) {
                prefix = ordinal + 1;
            } else if !self.has_written_row(
                &ReorderItemId::new(run_id, key.as_str()),
                SessionEventType::SessionContextCompacted,
            ) {
                break;
            }
            ordinal += 1;
        }
        prefix.max(ordinal.saturating_sub(held))
    }

    /// Prose replay is covered through item completion, including every delta in between.
    pub(crate) fn has_written_row(&self, id: &ReorderItemId, kind: SessionEventType) -> bool {
        self.written_items
            .rows
            .get(id)
            .is_some_and(|rows| rows.contains(&kind))
    }

    /// Consumes one matching replay. Either half of a tool call can be delivered first.
    pub(crate) fn take_written_row(&mut self, id: &ReorderItemId, kind: SessionEventType) -> bool {
        let Some(rows) = self.written_items.rows.get_mut(id) else {
            return false;
        };
        let written = rows.remove(&kind);
        if rows.is_empty() {
            self.written_items.rows.remove(id);
        }
        written
    }

    /// Register the item before dispatch, so the run still owns a review if writing fails.
    pub(super) fn open_tool(
        &mut self,
        id: ReorderItemId,
        thread_id: String,
        turn_id: String,
        run: CodexRowRun,
        action: Option<OpeningAction>,
        invocation: Option<&ToolActivityPayload>,
    ) {
        let openings = self.tool_openings.entry(id.provider_id).or_default();
        if CodexToolOpening::position(openings, id.run_id, &run.binding_id, id.server.as_deref())
            .is_none()
        {
            openings.push(CodexToolOpening {
                thread_id,
                turn_id,
                run,
                action,
                event_id: None,
                activity: invocation
                    .filter(|_| id.server.is_some())
                    .cloned()
                    .map(Box::new),
                server: id.server,
            });
        }
    }

    /// A held callback does not stop tools already executing in the same turn.
    pub(crate) fn has_open_tool(&self, thread: &str, turn: &str, run: RunId) -> bool {
        self.tool_openings
            .values()
            .flatten()
            .any(|call| call.thread_id == thread && call.turn_id == turn && call.run.run_id == run)
    }

    /// The item on exactly this execution.
    pub(super) fn tool_opening(
        &mut self,
        id: &str,
        run_id: RunId,
        binding_id: &RuntimeBindingId,
        server: Option<&str>,
    ) -> Option<&mut CodexToolOpening> {
        let openings = self.tool_openings.get_mut(id)?;
        let index = CodexToolOpening::position(openings, run_id, binding_id, server)?;
        openings.get_mut(index)
    }

    /// Remove only the item whose completion arrived.
    pub(super) fn take_tool_opening(
        &mut self,
        id: &str,
        run_id: RunId,
        binding_id: &RuntimeBindingId,
        server: Option<&str>,
    ) -> Option<CodexToolOpening> {
        let openings = self.tool_openings.get_mut(id)?;
        let index = CodexToolOpening::position(openings, run_id, binding_id, server)?;
        let opening = openings.swap_remove(index);
        if openings.is_empty() {
            self.tool_openings.remove(id);
        }
        Some(opening)
    }

    /// A command can outlive its turn. Prefer the reviewed thread and turn, using
    /// the exact run and binding to disambiguate two items on that conversation.
    pub(super) fn reviewed_tool(
        &self,
        id: &str,
        thread: &str,
        turn: Option<&str>,
        frame: Option<&CodexRowRun>,
    ) -> Option<&CodexToolOpening> {
        let mut candidates = self
            .tool_openings
            .get(id)?
            .iter()
            .filter(|call| call.thread_id == thread);
        let mut exact = candidates
            .clone()
            .filter(|call| turn == Some(call.turn_id.as_str()));
        if let Some(only) = exact.next()
            && exact.next().is_none()
        {
            return Some(only);
        }
        if let Some(frame) = frame {
            let mut matching =
                candidates.filter(|call| call.matches(frame.run_id, &frame.binding_id));
            let only = matching.next()?;
            return matching.next().is_none().then_some(only);
        }
        let only = candidates.next()?;
        candidates.next().is_none().then_some(only)
    }

    /// Takes only the answer of this turn, after its last message and before retiring its route.
    pub(crate) fn take_structured_output(&mut self, turn_id: &str) -> Option<StructuredRunOutput> {
        self.turn_opening_by_turn_id
            .get_mut(turn_id)?
            .structured_output
            .take()
    }

    /// Forgets what the helper on `helper_thread_id` was owed for the run or turn that just ended:
    /// a move under its message's run, a run waiting on that message, and an unread message note,
    /// which an older run's message would be.
    pub(crate) fn forget_helper_run_marks(&mut self, helper_thread_id: &str) {
        self.uncarried_helper_thread_ids.remove(helper_thread_id);
        self.waiting_helper_thread_ids.remove(helper_thread_id);
        self.helper_message_by_thread_id.remove(helper_thread_id);
    }

    /// Forgets the helper on `helper_thread_id` whole, once Codex no longer holds it.
    pub(crate) fn forget_resting_helper(&mut self, helper_thread_id: &str) {
        self.forget_helper_run_marks(helper_thread_id);
        self.child_contexts.forget(helper_thread_id);
        self.compaction_occurrences.forget(helper_thread_id);
        self.resting_helper_by_thread_id.remove(helper_thread_id);
    }

    /// When the session's one timer next fires: the earliest of a streamed piece's interval and a
    /// held tool row's wait for its start; `None` when nothing waits.
    pub(crate) fn next_deadline(&self) -> Option<tokio::time::Instant> {
        [
            self.streamed_text.next_deadline(),
            self.reorder_buffer.next_release(),
            self.pending_reviews.next_release(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// A turn's run epoch, given once, at the turn's first frame. `mint_epoch` counts across every
    /// record of the session, since its terminal gate outlives a resume.
    pub(crate) fn assign_turn_epoch(
        &mut self,
        turn_id: &str,
        mint_epoch: impl FnOnce() -> u64,
    ) -> u64 {
        *self
            .turn_epoch_by_turn_id
            .entry(turn_id.to_owned())
            .or_insert_with(mint_epoch)
    }

    /// Forgets what the memory held for a turn once its terminal was handled, the person's
    /// compaction it ran among it, its open wait, and for each of its items that never ended, an
    /// item the turn's interrupt cut off among them. A command still running keeps its row's ids,
    /// which its own end reads and lets go.
    pub(crate) fn forget_turn(&mut self, thread_id: &str, turn_id: &str) {
        self.helper_waits.end_turn(turn_id);
        self.turn_epoch_by_turn_id.remove(turn_id);
        self.started_turn_by_turn_id.remove(turn_id);
        self.turn_opening_by_turn_id.remove(turn_id);
        self.final_error_by_turn_id.remove(turn_id);
        self.retried_turn_ids.remove(turn_id);
        self.retried_run_id_by_turn_id.remove(turn_id);
        self.reply_started_turn_ids.remove(turn_id);
        self.forget_turn_items(thread_id, turn_id);
        self.unowned_turn_ids.remove(turn_id);
        self.self_started_turn_ids.remove(turn_id);
        if self.is_compaction_turn(turn_id) {
            self.compaction = None;
        }
        // A compaction item its turn ended before it completed holds a reading of no history.
        if self
            .compaction_item
            .as_ref()
            .is_some_and(|item| item.turn_id == turn_id)
        {
            self.compaction_item = None;
        }
    }

    /// Releases only this conversation's item starts and unfinished calls. A helper turn can
    /// have the same id as a lead turn, whose bookkeeping remains on the lead.
    pub(crate) fn forget_turn_items(&mut self, thread_id: &str, turn_id: &str) {
        self.child_contexts.finish_turn(thread_id, turn_id);
        for item in self
            .item_starts
            .remove(&(thread_id.to_owned(), turn_id.to_owned()))
            .unwrap_or_default()
            .keys()
        {
            let item_id = &item.provider_id;
            let running = self.running_command_by_item_id.get(item_id);
            if let Some(openings) = self.tool_openings.get_mut(item_id) {
                openings.retain(|call| {
                    if call.thread_id != thread_id
                        || call.turn_id != turn_id
                        || item.run_id != call.run.run_id
                        || item.server != call.server
                        || (item.server.is_none()
                            && running.is_some_and(|command| command.row == call.run))
                    {
                        return true;
                    }
                    self.reorder_buffer.forget_initiation(item);
                    false
                });
                if openings.is_empty() {
                    self.tool_openings.remove(item_id);
                }
            }
            if running.is_none() && !self.tool_openings.contains_key(item_id) {
                self.changes_by_item_id.remove(item_id);
            }
        }
    }

    /// Whether a turn's start is for no run to take: its run is opening as the session's own, its
    /// opening failed, or the person's compaction holds it.
    pub(crate) fn is_turn_taken_by_no_run(&self, turn_id: &str) -> bool {
        self.self_started_turn_opening.as_deref() == Some(turn_id)
            || self.unowned_turn_ids.contains(turn_id)
            || self.is_turn_taken_by_compaction(turn_id)
    }

    /// Whether the person's compaction runs in the turn `turn_id`, proven to be its own.
    pub(crate) fn is_compaction_turn(&self, turn_id: &str) -> bool {
        matches!(
            &self.compaction,
            Some(CodexCompaction::Running { turn_id: running, .. }) if running == turn_id
        )
    }

    /// Whether the person's compaction holds the turn `turn_id`, proven or not.
    pub(crate) fn is_turn_taken_by_compaction(&self, turn_id: &str) -> bool {
        matches!(
            &self.compaction,
            Some(
                CodexCompaction::Provisional { turn_id: held, .. }
                | CodexCompaction::Running { turn_id: held, .. }
            ) if held == turn_id
        )
    }

    /// Records a review as handled; `false` when it already was, so the repeat is dropped.
    pub(super) fn remember_review(&mut self, thread_id: &str, review_id: &str) -> bool {
        if self
            .seen_review_ids
            .iter()
            .any(|(thread, seen)| thread == thread_id && seen == review_id)
        {
            return false;
        }
        if self.seen_review_ids.len() == CODEX_SEEN_REVIEW_MEMORY {
            self.seen_review_ids.pop_front();
        }
        self.seen_review_ids
            .push_back((thread_id.to_owned(), review_id.to_owned()));
        true
    }
}
