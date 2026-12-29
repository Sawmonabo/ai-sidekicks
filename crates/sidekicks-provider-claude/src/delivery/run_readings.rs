//! What the stream reads off one session's process while it runs: the open turn's run, number,
//! opening message and the members of its command still to be reported, the messages taken while
//! no turn of their run was open, its readings (the
//! refusal, a failed call's words, the step messages counted), each run's start
//! report, the rows held for their tool call's start, the blocks streaming, the events each message
//! was written as, the steers written `now` and not yet named taken, the runs an interrupt stopped,
//! the turn gate, the command and tool-server tasks running, the run whose turn did not fit the
//! window with its failure kept for that turn's cut, and the running turn's tokens received and
//! task list. A turn's end settles its run's readings: a paused run keeps them for its next
//! turn, an interrupted one keeps them as the session's continuable run, and any other run's go
//! with it.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::event::declared_variants::RunAgentOutputPayload;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::events::CutGroupStart;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::reorder_buffer::{
    NormalizedEventReorderBuffer, ReorderBufferedEvent,
};
use sidekicks_provider::run::delivery::{
    DeliveryBinding, DeliveryOperation, InboundDelivery, LateAppendableRow,
};
use sidekicks_provider::run::state_entry::{RunStateEntry, RunStateReport};
use sidekicks_provider::terminal_emission_gate::TerminalEmissionGate;
use sidekicks_store::transcript::whole_patch::stored_patch_files_body;
use tokio::sync::watch;

use crate::DESCRIPTOR;
use crate::delivery::commands::ClaudeCommandTasks;
use crate::delivery::mcp_tasks::ClaudeToolServerTasks;
use crate::delivery::mcp_tasks::restored_calls::ClaudeRestoredCalls;
use crate::delivery::messages::{
    ClaudeHelperToolCalls, ClaudeMessageBody, ClaudeMessageRow, ClaudeOpenToolCall,
};
use crate::delivery::peer_arrival::ClaudePeerTurn;
use crate::delivery::stream::daemon_ends::ClaudeDaemonEndedRun;
use crate::delivery::stream::origin::TurnOrigins;
use crate::delivery::stream::request::RequestReports;
use crate::delivery::stream::resumes::ClaudeHelperResumes;
use crate::delivery::streamed_blocks::{ClaudeStreamedBlockKey, ClaudeStreamedBlocks};
use crate::delivery::turn_end::ClaudeTurnEnd;
use crate::delivery::turn_readings::ClaudeTurnReadings;
use crate::hooks::callbacks::helper_calls::ClaudeHelperOpening;
use crate::hooks::peer_send::ClaudeTurnSenders;
use crate::run::routes::ClaudeRunRoutes;
use crate::session::state::CLAUDE_THREAD_FRAME_ROUTER_CONFIG;

/// The id of an event a row was written as.
pub(crate) type ClaudeEventId = FreeFormText<EVENT_FIELD_MAX_LEN>;

/// What a row was read from, whose events a later choice names: its frame's own uuid, or the
/// streamed block it was a piece of.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ClaudeMessageKey {
    /// The frame's `uuid`.
    Uuid(String),
    /// The streamed block's key.
    Block(ClaudeStreamedBlockKey),
}

/// The turn the stream opened, on the run that holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeOpenTurn {
    /// The run.
    pub(crate) run_id: RunId,
    /// Its binding.
    pub(crate) binding_id: RuntimeBindingId,
    /// The turn's number within its run; `None` once the run had ended as the turn opened.
    pub(crate) turn_number: Option<SafeInt<1>>,
    /// The uuid of the message that opened it; `None` for a turn Claude Code started itself or a
    /// continued one, which opened on no message written.
    pub(crate) opening: Option<String>,
    /// A prompt, continuation or peer message opened or joined this turn.
    pub(crate) has_input: bool,
    /// The run's messages written before the turn opened and not yet reported taken, which
    /// Claude Code reports as members of the command the turn took until the turn's
    /// `system/init`; empty from then on.
    pub(crate) awaited_members: Vec<QueueItemId>,
    /// Where the cut group of the command the turn took begins, which a member reported after the
    /// turn's start names; `None` until a turn opened at no message lands its first member.
    pub(crate) group_start: Option<CutGroupStart>,
}

impl ClaudeOpenTurn {
    /// Where `message_id`, reported taken in this turn, begins its cut group: a member of the
    /// command the turn took names the group's start, the first member of a turn opened at no
    /// message naming none and becoming that start; any other message is a command of its own.
    pub(crate) fn take_group_start(&mut self, message_id: QueueItemId) -> Option<CutGroupStart> {
        self.has_input = true;
        let at = self
            .awaited_members
            .iter()
            .position(|awaited| *awaited == message_id)?;
        self.awaited_members.swap_remove(at);
        if self.group_start.is_none() {
            self.group_start = Some(CutGroupStart::Message { message_id });
            return None;
        }
        self.group_start.clone()
    }
}

/// One of the person's messages Claude Code took while no turn of its run was open, which lands
/// in that run's next turn once the turn is numbered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeTakenMessage {
    /// The run it was written for.
    pub(crate) run_id: RunId,
    /// Its queue item.
    pub(crate) message_id: QueueItemId,
}

/// What a row is written as: a row that takes the stamp when late, a row appended after its run,
/// or a reasoning update.
#[derive(Debug)]
pub(crate) enum ClaudeRow {
    /// A row the run engine stamps when it is late.
    Late(LateAppendableRow),
    /// A row appended after its run, never stamped: a held call's move to the background and
    /// its close.
    AfterRun(LateAppendableRow),
    /// An assistant's reasoning, whose text is the row's body.
    Thinking(RunAgentOutputPayload),
}

/// One row bound for the run engine on its run's binding, owned while the reorder buffer holds it.
#[derive(Debug)]
pub(crate) struct ClaudeRowDelivery {
    /// The binding.
    pub(crate) binding_id: RuntimeBindingId,
    /// The tool call the row opens or continues, and whether it opens it.
    pub(crate) operation: Option<(String, bool)>,
    /// The row.
    pub(crate) row: ClaudeRow,
    /// The prose and any patch the row carries, stored beside its payload.
    pub(crate) body: Option<String>,
    /// The message or streamed block the row came from, whose events a choice names later.
    pub(crate) message_key: Option<ClaudeMessageKey>,
}

impl ClaudeRowDelivery {
    /// One message row on `binding_id`, keyed by the message or block it came from.
    pub(crate) fn of_message(
        binding_id: &RuntimeBindingId,
        row: ClaudeMessageRow,
        message_key: Option<ClaudeMessageKey>,
    ) -> ReorderBufferedEvent<Self> {
        let operation = row
            .operation()
            .map(|operation| (operation.correlation_key.to_owned(), operation.is_opening));
        let ClaudeMessageRow {
            tool_call_id,
            pairing_role,
            row,
            body,
        } = row;
        let body = match body {
            ClaudeMessageBody::Absent => None,
            ClaudeMessageBody::Text(text) => Some(text),
            ClaudeMessageBody::Patch { file, output } => Some(stored_patch_files_body(
                std::slice::from_ref(&file),
                &output,
            )),
        };
        ReorderBufferedEvent {
            tool_call_id,
            pairing_role,
            event: Self {
                binding_id: binding_id.clone(),
                operation,
                row,
                body,
                message_key,
            },
        }
    }
}

impl ClaudeRow {
    /// The run engine's delivery the row goes out as on `binding_id`, carrying `body` and
    /// borrowing the key of `operation`.
    pub(crate) fn into_inbound(
        self,
        binding_id: RuntimeBindingId,
        operation: Option<&(String, bool)>,
        body: Option<String>,
    ) -> InboundDelivery<'_> {
        let bound = |binding_id| DeliveryBinding {
            binding_id,
            operation: operation.map(|(correlation_key, is_opening)| DeliveryOperation {
                correlation_key,
                is_opening: *is_opening,
            }),
        };
        match self {
            Self::Thinking(payload) => InboundDelivery::ThinkingUpdate {
                binding: bound(binding_id),
                payload,
                content: body.unwrap_or_default(),
            },
            Self::Late(row) => InboundDelivery::SessionRow {
                binding: bound(binding_id),
                row,
                content: body,
            },
            Self::AfterRun(row) => InboundDelivery::AfterRunRow {
                binding_id,
                row,
                content: body,
            },
        }
    }
}

/// What the stream holds for one session while its process runs. Its lock is never held across
/// an await.
pub(crate) struct ClaudeStreamSession {
    /// The tool calls the lead started and has not answered.
    pub(crate) open_tool_calls: HashMap<String, ClaudeOpenToolCall>,
    /// The tool calls the helpers started and have not answered, kept for their traces.
    pub(crate) helper_tool_calls: ClaudeHelperToolCalls,
    /// The rows held for their tool call's start.
    pub(crate) buffer: NormalizedEventReorderBuffer<ClaudeRowDelivery>,
    /// The turn the stream opened, until its end.
    pub(crate) turn: Option<ClaudeOpenTurn>,
    /// The messages taken while no turn of their run was open, in the order taken, emptied at
    /// every turn's opening.
    pub(crate) taken_without_turn: Vec<ClaudeTakenMessage>,
    /// The messages taken while no turn of their run was open that a continued turn lands ahead
    /// of the first frame read after it, back among those taken with no turn when the continue
    /// is put back first.
    pub(crate) continued_landings: Vec<ClaudeTakenMessage>,
    /// The runs whose start report was delivered.
    pub(crate) initialized_runs: HashSet<RunId>,
    /// The words for each failed or refused call of the turn: Claude Code's reason for a refusal
    /// where its `permission_denied` frame sent one, else the first words it sent the model.
    pub(crate) failed_call_words: HashMap<String, String>,
    /// The refusal no other model took, which ends the turn refused.
    pub(crate) refusal: Option<RunFailureCause>,
    /// Whether Claude Code ended the turn's goal checks at its cap on unmet checks in a row.
    pub(crate) is_goal_check_capped: bool,
    /// The runs whose turn the driver's own interrupt is stopping.
    pub(crate) interrupted_runs: HashSet<RunId>,
    /// The newest run whose turn ended interrupted, kept for its next turn, and whether it holds
    /// the session's turn into the one Claude Code starts with the steers it kept.
    pub(crate) continuable_run: Option<(RunId, bool)>,
    /// The events each message of the open turn was written as, by its uuid or its block's key.
    pub(crate) event_ids_by_message_key: HashMap<ClaudeMessageKey, Vec<ClaudeEventId>>,
    /// The lead's messages of the open turn already counted as a step, by message id.
    pub(crate) counted_step_messages: HashSet<String>,
    /// Mirrored request readings and routed blocks can arrive in either order.
    pub(crate) request_reports: RequestReports,
    /// Native command ownership and the window for a Monitor wake.
    pub(crate) turn_origins: TurnOrigins,
    /// The text and thinking the process is streaming.
    pub(crate) streamed_blocks: ClaudeStreamedBlocks,
    /// The steers written `now` that no `result` has yet named taken.
    pub(crate) now_steers: HashSet<String>,
    /// The run the reader kept holding the turn until the stream settles its end.
    pub(crate) reader_carried_run: Option<RunId>,
    /// The runs whose end the daemon writes itself.
    pub(crate) daemon_ended: HashMap<RunId, ClaudeDaemonEndedRun>,
    /// The last successful end held for another message or an independent agent's background work.
    pub(crate) carried_ends: HashMap<RunId, ClaudeTurnEndDelivery>,
    /// The independent run Claude Code last reported idle, cleared on a running report.
    pub(crate) idle_agent_run: Option<RunId>,
    /// The independent run whose background command has a notification awaiting a result.
    pub(crate) pending_command_notification: Option<RunId>,
    /// The newest run whose turn did not fit the window even after compaction, with its failure
    /// until the cut of that turn has it delivered.
    pub(crate) too_long_run: Option<ClaudeTooLongRun>,
    /// The session's terminal gate.
    pub(crate) gate: TerminalEmissionGate,
    /// The shell and Monitor tasks running, and the lines of the calls that start them.
    pub(crate) command_tasks: ClaudeCommandTasks,
    /// The tool servers' background calls held open until their tasks end.
    pub(crate) tool_server_tasks: ClaudeToolServerTasks,
    /// The held calls a resume rebuilt that await their restored start.
    pub(crate) restored_calls: ClaudeRestoredCalls,
    /// What the working line reads about the lead's running turn.
    pub(crate) turn_readings: ClaudeTurnReadings,
    /// Whether the open turn already took a message.
    pub(crate) has_turn_message: bool,
    /// Who sent the open turn's messages from other sessions, which the send hook reads.
    pub(crate) turn_senders: ClaudeTurnSenders,
    /// The peer frames this turn took and the answer to its opening.
    pub(crate) peer_turn: ClaudePeerTurn,
    /// The helpers' newest own runs and the `SendMessage` calls read, which a resume goes by.
    pub(crate) helper_resumes: ClaudeHelperResumes,
    /// Each helper call that names a model or an effort, by call id, from its pre-tool hook until
    /// its helper's start takes it, a hook of it is withdrawn, a held call is denied, the call
    /// fails or its caller's turn ends.
    pub(crate) helper_calls: HashMap<String, ClaudeHelperOpening>,
}

/// A turn's end on its run's binding, held for a daemon decision, a pending message or
/// background work that can start another turn.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeTurnEndDelivery {
    /// The run's binding.
    pub(crate) binding_id: RuntimeBindingId,
    /// The turn's end as it composed.
    pub(crate) end: ClaudeTurnEnd,
    /// The turn's number, absent for an unnumbered turn or one whose end is already recorded.
    pub(crate) turn_number: Option<SafeInt<1>>,
}

/// A run whose turn did not fit the window even after compaction: its failure is kept until the
/// cut of that turn is answered, the run keeping the session's turn and its turn open meanwhile, so
/// a steer Claude Code starts its own turn with lands in that one; every other turn end of the run
/// is dropped, before the failure is delivered and after.
#[derive(Debug)]
pub(crate) struct ClaudeTooLongRun {
    /// The run.
    pub(crate) run_id: RunId,
    /// Its failure, until the cut's answer has it delivered.
    pub(crate) failure: Option<ClaudeTurnEndDelivery>,
    /// Turns `true` once the run's one end is delivered, which a stop of the run waits for.
    pub(crate) ended: watch::Sender<bool>,
}

impl ClaudeTooLongRun {
    /// `run_id`, with `failure` kept for the cut of its turn.
    pub(crate) fn new(run_id: RunId, failure: ClaudeTurnEndDelivery) -> Self {
        Self {
            run_id,
            failure: Some(failure),
            ended: watch::Sender::new(false),
        }
    }
}

/// How a turn's end left its run, which decides what of its readings stay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeEndedAs {
    /// Paused: its next turn reads on.
    Paused,
    /// Interrupted: continuable by a send or the turn Claude Code starts with the kept steers.
    Interrupted,
    /// Any other end.
    Ended,
}

impl ClaudeStreamSession {
    /// Empty readings for a process.
    pub(crate) fn new() -> Self {
        Self {
            open_tool_calls: HashMap::new(),
            helper_tool_calls: ClaudeHelperToolCalls::default(),
            buffer: NormalizedEventReorderBuffer::new(
                DESCRIPTOR.provider_id(),
                CLAUDE_THREAD_FRAME_ROUTER_CONFIG.max_pending_hold_frames,
                CLAUDE_THREAD_FRAME_ROUTER_CONFIG.pending_registration_timeout,
            ),
            turn: None,
            taken_without_turn: Vec::new(),
            continued_landings: Vec::new(),
            initialized_runs: HashSet::new(),
            failed_call_words: HashMap::new(),
            refusal: None,
            is_goal_check_capped: false,
            interrupted_runs: HashSet::new(),
            continuable_run: None,
            event_ids_by_message_key: HashMap::new(),
            counted_step_messages: HashSet::new(),
            request_reports: RequestReports::default(),
            turn_origins: TurnOrigins::default(),
            streamed_blocks: ClaudeStreamedBlocks::new(),
            now_steers: HashSet::new(),
            reader_carried_run: None,
            daemon_ended: HashMap::new(),
            carried_ends: HashMap::new(),
            idle_agent_run: None,
            pending_command_notification: None,
            too_long_run: None,
            gate: TerminalEmissionGate::new(),
            command_tasks: ClaudeCommandTasks::default(),
            tool_server_tasks: ClaudeToolServerTasks::default(),
            restored_calls: ClaudeRestoredCalls::default(),
            turn_readings: ClaudeTurnReadings::default(),
            has_turn_message: false,
            turn_senders: ClaudeTurnSenders::default(),
            peer_turn: ClaudePeerTurn::default(),
            helper_resumes: ClaudeHelperResumes::default(),
            helper_calls: HashMap::new(),
        }
    }

    /// Settles what a turn's end leaves of `run_id`: nothing for a run left paused, the session's
    /// continuable run for an interrupted one, carried into Claude Code's next turn when
    /// `is_carried`, and any other run's readings forgotten.
    pub(crate) fn settle_ended_run(
        &mut self,
        routes: &ClaudeRunRoutes,
        run_id: RunId,
        ended: ClaudeEndedAs,
        is_carried: bool,
    ) {
        match ended {
            ClaudeEndedAs::Paused => {}
            ClaudeEndedAs::Interrupted => {
                if let Some((previous, _)) = self.continuable_run
                    && previous != run_id
                {
                    self.forget_ended_run(routes, previous);
                }
                self.open_tool_calls.clear();
                self.continuable_run = Some((run_id, is_carried));
            }
            ClaudeEndedAs::Ended => self.forget_ended_run(routes, run_id),
        }
    }

    /// Settles `run_id` as ended outside a turn's own end: its open turn, where the stream holds
    /// one, goes with its route and readings.
    pub(crate) fn settle_run_ended_outside_turn(
        &mut self,
        routes: &ClaudeRunRoutes,
        run_id: RunId,
    ) {
        if self.turn.as_ref().is_some_and(|turn| turn.run_id == run_id) {
            self.turn = None;
        }
        self.settle_ended_run(routes, run_id, ClaudeEndedAs::Ended, false);
    }

    /// Takes the continuable run as a turn of `run_id` opens, forgetting it when the turn is
    /// another run's; answers whether this turn is the one Claude Code started with the steers the
    /// run kept, which continues it.
    pub(crate) fn take_continuable_run(&mut self, routes: &ClaudeRunRoutes, run_id: RunId) -> bool {
        match self.continuable_run.take() {
            Some((continuable, is_carried)) if continuable == run_id => is_carried,
            Some((continuable, _)) => {
                self.forget_ended_run(routes, continuable);
                false
            }
            None => false,
        }
    }

    // An ended run's route and start report, and the tool calls its turn left open, which can no
    // longer complete.
    fn forget_ended_run(&mut self, routes: &ClaudeRunRoutes, run_id: RunId) {
        routes.forget_run(run_id);
        self.carried_ends.remove(&run_id);
        if self.idle_agent_run == Some(run_id) {
            self.idle_agent_run = None;
        }
        if self.pending_command_notification == Some(run_id) {
            self.pending_command_notification = None;
        }
        self.initialized_runs.remove(&run_id);
        self.open_tool_calls.clear();
    }
}

impl ClaudeEndedAs {
    /// How `change` leaves its run; a turn end that moves no run leaves it paused, as only a turn
    /// Claude Code started on a paused run moves none.
    pub(crate) fn of(change: Option<&RunStateReport>) -> Self {
        match change.map(|change| &change.entry) {
            None | Some(RunStateEntry::Paused | RunStateEntry::Pausing) => Self::Paused,
            Some(RunStateEntry::Interrupted { .. }) => Self::Interrupted,
            Some(
                RunStateEntry::Starting
                | RunStateEntry::Running { .. }
                | RunStateEntry::WaitingForApproval
                | RunStateEntry::WaitingForInput
                | RunStateEntry::Completed { .. }
                | RunStateEntry::Stopped { .. }
                | RunStateEntry::Failed { .. },
            ) => Self::Ended,
        }
    }
}
