//! A compaction's frames on the session's task, whoever holds the turn: Claude Code's `status`
//! frames say the session is compacting and when it is done, each boundary lands one `Context
//! compacted` row with the counts it states and the summary the frame after it carries, under the
//! run that leads or with none, and the turn of the session's own `/compact`, known by the uuid it
//! was written under and closed by the `result` naming that uuid or else by the command's own
//! `completed` or `cancelled`, ends the command's wait applied at its own boundary and keeps
//! Claude Code's words for a compaction that did not compact; a drop of that command before its
//! turn started frees its hold and ends its wait at once, as no turn of it follows.

use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::context_window::ContextWindowSource;
use sidekicks_contracts::event::usage::{
    ContextRequest, SessionContextCompactedPayload, UsageContextWindowUpdatedPayload,
};
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::compaction_wait::CompactionTurnEnd;
use sidekicks_provider::driver::contract::error::{bound_provider_words, read_provider_words};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{InboundDelivery, LateAppendableRow, SessionScopedRow};
use sidekicks_std::mutex_lock::lock;
use uuid::Uuid;

use super::body::read_frame_members;
use super::{ClaudeDeliveryStream, ClaudeFirstRequest, ClaudeSessionStream};
use crate::DESCRIPTOR;
use crate::compaction::summary::{read_compaction_summary, strip_claude_framing};
use crate::compaction::{CLAUDE_COMPACTION_COMMAND_NAME, names_compaction_command};
use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;
use crate::frame_routing::ClaudeHelperContext;
use crate::run::routes::ClaudeBoundRun;
use crate::session::arrivals::mirror::HelperCompaction;
use crate::session::transport::declarations::{
    ClaudeCommandLifecycle, ClaudeCommandState, ClaudeCompactionBoundaryObservation,
    ClaudeInboundFrameObservation,
};

/// The `status` Claude Code reports while it compacts.
const CLAUDE_COMPACTING_STATUS: &str = "compacting";

/// The `compact_result` of a compaction Claude Code attempted and did not finish.
const CLAUDE_COMPACTION_FAILED: &str = "failed";

/// The lead-ins Claude Code puts ahead of a failure's words.
const CLAUDE_FAILURE_LEAD_INS: [&str; 2] = ["API Error: ", "Error: "];

/// Claude Code's words for a conversation with nothing to compact, a closing full stop aside: no
/// messages at all, or too few rounds since the last compaction.
const CLAUDE_NOTHING_TO_COMPACT: [&str; 2] =
    ["No messages to compact", "Not enough messages to compact"];

/// What the stream reads of a session's compactions: whether one runs, the boundary whose row
/// waits for the frame after it, the last boundary whose row landed, the session's own `/compact`
/// and its turn, and the words of a compaction in the turn that did not compact.
#[derive(Default)]
pub(crate) struct ClaudeCompactionReading {
    is_compacting: bool,
    pending: Option<ClaudePendingBoundary>,
    // Held so a boundary frame read twice lands one row.
    last_landed_boundary: Option<String>,
    // A /compact can answer the moved account's first request without a message_start.
    request: Option<ClaudeCompactionRequest>,
    // A failed compaction's `compact_error`, which wins over the command's answer.
    compact_error: Option<String>,
    // Claude Code's own answer to the compaction's command, in that command's turn.
    command_answer: Option<String>,
    // The uuid the session's own `/compact` was written under, until the `result` naming it, its
    // completion or drop, a write of it that never left or the process's end.
    command_uuid: Option<Uuid>,
    // Whether Claude Code runs that command's turn now.
    is_command_turn: bool,
    // Whether the turn that settles next is that command's, marked at its `result`.
    has_command_turn_ended: bool,
}

/// One lead frame as the compaction reading takes it.
pub(super) struct ClaudeCompactionFrame<'frame> {
    /// The frame's kind.
    pub(super) kind: &'frame ClaudeWireFrameKind,
    /// The frame's kind as Claude Code wrote it, which a boundary's row is delivered as.
    pub(super) frame_kind: &'frame str,
    /// The frame, whole.
    pub(super) text: &'frame str,
    /// Its top-level members, read for any frame but a message.
    pub(super) members: &'frame Map<String, Value>,
    /// The message an `assistant` or `user` frame carries.
    pub(super) message: Option<&'frame ClaudeMessageFrame>,
    /// The boundary counts or the result's input and per-model usage, where reported.
    pub(super) observation: &'frame ClaudeInboundFrameObservation,
    /// The run that leads the turn, `None` where none does.
    pub(super) lead: Option<&'frame ClaudeBoundRun>,
    /// Whether the turn is the session's own `/compact`'s, which no run leads.
    pub(super) is_command_turn: bool,
}

// A held command's written uuid or a steer's input named by its init. A manual boundary
// proves it compacted. Only the same input's result can confirm it generated model output.
struct ClaudeCompactionRequest {
    input: Uuid,
    has_manual_boundary: bool,
}

impl ClaudeCompactionRequest {
    fn from_init(frame: &ClaudeCompactionFrame<'_>, command_uuid: Option<Uuid>) -> Option<Self> {
        let input = if frame.is_command_turn {
            command_uuid?
        } else {
            let [named] = init_inputs(frame.members) else {
                return None;
            };
            Uuid::parse_str(named.as_str()?).ok()?
        };
        Some(Self {
            input,
            has_manual_boundary: false,
        })
    }

    fn answered_by(&self, frame: &ClaudeCompactionFrame<'_>) -> bool {
        // The held command is identified by its written uuid. A steer must also identify
        // itself as /compact because a run can take other inputs.
        self.has_manual_boundary
            && (frame.is_command_turn
                || (frame.lead.is_some()
                    && read_non_empty_string(frame.members, "local_command")
                        == Some(CLAUDE_COMPACTION_COMMAND_NAME)))
            && *frame.kind == ClaudeWireFrameKind::ResultSuccess
            && frame.members.get("is_error").and_then(Value::as_bool) == Some(false)
            // This result's output only. A resumed process can inherit the previous payer's
            // totals and even a cancelled /compact can return a successful result.
            && frame.observation.model_costs.as_ref().is_some_and(|models| {
                models.iter().any(|model| model.counts.output.is_some_and(|tokens| tokens > 0))
            })
    }
}

// A boundary read whose row waits for the frame after it, which may be its summary.
struct ClaudePendingBoundary {
    uuid: Option<String>,
    frame_kind: String,
    run: Option<ClaudeBoundRun>,
    observation: Option<ClaudeCompactionBoundaryObservation>,
}

impl ClaudeDeliveryStream {
    /// Reads `frame` for the session's compaction: a row waiting on its boundary lands first, with
    /// the summary where `frame` is it (the first frame after the boundary, a synthetic lead `user`
    /// frame that is no echo), else plain; a `status` frame says whether the session compacts, a
    /// failed one keeping its `compact_error`; a boundary waits for the frame after it, and in the
    /// command's turn ends the command's wait applied; a `result` ends the compacting; and in the
    /// command's turn Claude Code's own answer is kept. A frame the stream sets aside before this
    /// reading (a task's, a `command_lifecycle`, a `rate_limit_event`, a helper's) never counts as
    /// the frame after a boundary. Answers whether `frame` was the summary, which lands nothing
    /// else.
    pub(super) async fn read_compaction_frame(
        &self,
        session: &ClaudeSessionStream,
        frame: ClaudeCompactionFrame<'_>,
    ) -> bool {
        let pending = lock(&session.compaction).pending.take();
        if let Some(pending) = pending {
            let is_synthetic_user = *frame.kind == ClaudeWireFrameKind::User
                && frame.message.is_some_and(ClaudeMessageFrame::is_synthetic);
            let summary = is_synthetic_user
                .then(|| read_compaction_summary(frame.text))
                .flatten();
            let is_summary = summary.is_some();
            self.land_compacted_row(session, pending, summary.as_deref())
                .await;
            if is_summary {
                return true;
            }
        }
        if *frame.kind == ClaudeWireFrameKind::SystemInit {
            let watching = session.is_watching_first_request();
            let mut reading = lock(&session.compaction);
            reading.request = if watching && (frame.is_command_turn || frame.lead.is_some()) {
                ClaudeCompactionRequest::from_init(&frame, reading.command_uuid)
            } else {
                None
            };
        } else if *frame.kind == ClaudeWireFrameKind::SystemStatus {
            self.read_compaction_status(session, frame.members);
        } else if *frame.kind == ClaudeWireFrameKind::SystemCompactBoundary {
            self.publish_compacting(session, false);
            // Only a boundary of the command's own turn proves the command compacted; a compaction
            // Claude Code ran in another turn meanwhile lands its row and leaves the wait.
            if frame.is_command_turn {
                self.dependencies
                    .pending_compactions
                    .observe_boundary(&session.session_id.to_string());
            }
            let uuid = read_non_empty_string(frame.members, "uuid").map(str::to_owned);
            let mut reading = lock(&session.compaction);
            if uuid.is_none() || reading.last_landed_boundary != uuid {
                if uuid.is_some()
                    && let Some(request) = &mut reading.request
                    && let Some(metadata) = frame.members.get("compact_metadata")
                    && metadata.get("trigger").and_then(Value::as_str) == Some("manual")
                {
                    request.has_manual_boundary = true;
                }
                reading.pending = Some(ClaudePendingBoundary {
                    uuid,
                    frame_kind: frame.frame_kind.to_owned(),
                    run: frame.lead.cloned(),
                    observation: frame.observation.compaction_boundary,
                });
            }
        } else if *frame.kind == ClaudeWireFrameKind::Assistant && frame.is_command_turn {
            if let Some(message) = frame.message
                && message.is_written_by_claude_code()
                && let Some(words) = message.text()
            {
                lock(&session.compaction).command_answer = Some(words.to_owned());
            }
        } else if frame.kind.is_result() {
            let request = lock(&session.compaction)
                .request
                .take_if(|request| frame.observation.result_input_uuid == Some(request.input));
            if request.is_some_and(|request| request.answered_by(&frame)) {
                session.settle_first_request(ClaudeFirstRequest::Answered);
            }
            self.publish_compacting(session, false);
        }
        false
    }

    /// Reads a `command_lifecycle` frame for the session's own `/compact`: `started` naming its
    /// uuid opens the command's turn, ahead of any status frame of that turn, dropping words
    /// another turn left; a drop naming it (`cancelled`, `discarded`, `refused`) before its turn
    /// started, after which no turn and no `result` come, forgets the command, frees its hold and
    /// ends its wait uncompacted, with no words, as Claude Code gives none. Its `completed`, which
    /// Claude Code sends after the turn's `result`, or its `cancelled` once its turn is open, ends
    /// the command where no `result` named it: the command is forgotten, its hold freed and its
    /// wait ended with the turn's words. Answers whether it let the command's hold go, which no
    /// turn's settlement follows.
    pub(super) fn read_compaction_command_lifecycle(
        &self,
        session: &ClaudeSessionStream,
        command: &ClaudeCommandLifecycle,
    ) -> bool {
        let command_uuid = {
            let mut reading = lock(&session.compaction);
            let Some(command_uuid) = reading.command_uuid else {
                return false;
            };
            if !names_compaction_command(&command.command_uuid, command_uuid) {
                return false;
            }
            match command.state {
                ClaudeCommandState::Started => {
                    if !reading.is_command_turn {
                        reading.compact_error = None;
                        reading.command_answer = None;
                        reading.is_command_turn = true;
                    }
                    return false;
                }
                // No turn of it ran, so it has no words of its own.
                ClaudeCommandState::Dropped(_) if !reading.is_command_turn => {}
                // Settled here, since no `result` that ended the turn named the command.
                ClaudeCommandState::Completed | ClaudeCommandState::Dropped(_) => {
                    reading.is_command_turn = false;
                    reading.has_command_turn_ended = true;
                }
            }
            if reading
                .request
                .as_ref()
                .is_some_and(|request| request.input == command_uuid)
            {
                reading.request = None;
            }
            reading.command_uuid = None;
            command_uuid
        };
        let session_id = session.session_id;
        self.dependencies
            .routes
            .release_command_turn(session_id, command_uuid);
        // The words of a turn that ran; a drop before its turn started has none.
        let turn_end = session.take_compaction_turn_end().unwrap_or_default();
        self.dependencies
            .pending_compactions
            .observe_turn_end(&session_id.to_string(), turn_end);
        true
    }

    /// Lands the row of a boundary whose summary never came, says the session no longer compacts
    /// and forgets the session's own `/compact`, as its process is gone or a fork took its place.
    pub(crate) async fn settle_compaction_at_exit(&self, session: &ClaudeSessionStream) {
        let pending = {
            let mut reading = lock(&session.compaction);
            reading.request = None;
            reading.command_uuid = None;
            reading.is_command_turn = false;
            reading.has_command_turn_ended = false;
            reading.pending.take()
        };
        if let Some(pending) = pending {
            self.land_compacted_row(session, pending, None).await;
        }
        self.publish_compacting(session, false);
    }

    // A `status` frame says whether the session compacts now; a compaction that failed keeps
    // Claude Code's words for it.
    fn read_compaction_status(&self, session: &ClaudeSessionStream, members: &Map<String, Value>) {
        let status = members.get("status").and_then(Value::as_str);
        let result = members.get("compact_result").and_then(Value::as_str);
        if result == Some(CLAUDE_COMPACTION_FAILED)
            && let Some(error) = read_non_empty_string(members, "compact_error")
        {
            lock(&session.compaction).compact_error = Some(error.to_owned());
        }
        self.publish_compacting(session, status == Some(CLAUDE_COMPACTING_STATUS));
    }

    // Publishes whether the session compacts, only where that changed.
    fn publish_compacting(&self, session: &ClaudeSessionStream, is_compacting: bool) {
        let was_compacting =
            std::mem::replace(&mut lock(&session.compaction).is_compacting, is_compacting);
        if was_compacting != is_compacting {
            self.dependencies
                .context
                .publish_compacting(session.session_id, is_compacting);
        }
    }

    // Lands `pending`'s row, with `summary`'s text where its summary came, under the run that led
    // its boundary or as the session's own where none did.
    async fn land_compacted_row(
        &self,
        session: &ClaudeSessionStream,
        pending: ClaudePendingBoundary,
        summary: Option<&str>,
    ) {
        let ClaudePendingBoundary {
            uuid,
            frame_kind,
            run,
            observation,
        } = pending;
        lock(&session.compaction).last_landed_boundary = uuid;
        self.send_compaction(session, run.as_ref(), &frame_kind, observation, summary)
            .await;
    }

    /// Claude reports separate input, cache read and cache creation counts.
    /// Its assistant frame carries no helper window capacity. A partial request
    /// keeps its reported axes but cannot establish the full input size.
    pub(super) async fn take_helper_context(
        &self,
        session: &ClaudeSessionStream,
        helper: &str,
        observation: ClaudeHelperContext,
    ) {
        let Some((run_id, route)) = session.bound_helper(helper) else {
            return;
        };
        if !Arc::ptr_eq(&observation.invocation, &route.backgrounded) {
            return;
        }
        let run = ClaudeBoundRun {
            run_id,
            binding_id: route.binding_id,
        };
        self.send_helper_context(session, &run, route.agent_id, observation)
            .await;
    }

    pub(super) async fn send_helper_context(
        &self,
        session: &ClaudeSessionStream,
        run: &ClaudeBoundRun,
        helper: SubagentId,
        observation: ClaudeHelperContext,
    ) {
        if !session.lock().request_reports.accepts_context(
            run.run_id,
            observation.response,
            observation.is_first,
        ) {
            return;
        }
        let counts = observation.counts;
        let request = ContextRequest::from(counts);
        if request == ContextRequest::default() {
            return;
        }
        let used = counts
            .input
            .zip(counts.cached_input)
            .zip(counts.cache_write_input)
            .and_then(|((input, read), write)| input.checked_add(read)?.checked_add(write));
        let row = LateAppendableRow::UsageContextWindowUpdated(UsageContextWindowUpdatedPayload {
            session_id: session.session_id,
            run_id: Some(run.run_id),
            subagent_id: Some(helper),
            model_id: observation.model_id,
            window_used_tokens: used.and_then(SafeInt::new),
            window_max_tokens: None,
            window_source: ContextWindowSource::ProviderReported,
            last_request: Some(request),
            is_compacting: false,
            exceeded: false,
            source_epoch: None,
            source_position: None,
        });
        self.send_row(session, run, row, "assistant").await;
    }

    /// A helper boundary updates only its own run, never a lead command or context read.
    pub(super) async fn take_helper_compaction(
        &self,
        session: &ClaudeSessionStream,
        row: HelperCompaction,
    ) {
        let Some((run_id, route)) = session.bound_helper(&row.helper) else {
            return;
        };
        if !Arc::ptr_eq(&row.invocation, &route.backgrounded) {
            return;
        }
        session.lock().request_reports.clear_context(run_id);
        let child = ClaudeBoundRun {
            run_id,
            binding_id: route.binding_id,
        };
        self.send_compaction(
            session,
            Some(&child),
            "system/compact_boundary",
            row.counts,
            row.summary.as_deref(),
        )
        .await;
    }

    async fn send_compaction(
        &self,
        session: &ClaudeSessionStream,
        run: Option<&ClaudeBoundRun>,
        frame_kind: &str,
        observation: Option<ClaudeCompactionBoundaryObservation>,
        summary: Option<&str>,
    ) {
        let summary = summary
            .map(strip_claude_framing)
            .and_then(|summary| bound_provider_words(&summary));
        let payload = SessionContextCompactedPayload {
            session_id: session.session_id,
            run_id: run.map(|run| run.run_id),
            provider: DESCRIPTOR.provider_id(),
            provider_occurrence: None,
            trigger: observation.and_then(|o| o.trigger),
            duration_ms: observation
                .and_then(|o| o.duration_ms)
                .and_then(SafeInt::new),
            pre_compaction_tokens: observation
                .and_then(|observation| observation.pre_tokens)
                .and_then(SafeInt::new),
            post_compaction_tokens: observation
                .and_then(|observation| observation.post_tokens)
                .and_then(SafeInt::new),
            summary,
            source_epoch: None,
            source_position: None,
        };
        if let Some(run) = run {
            let row = LateAppendableRow::SessionContextCompacted(payload);
            self.send_row(session, run, row, frame_kind).await;
        } else {
            let delivery = InboundDelivery::SessionEvent {
                row: SessionScopedRow::ContextCompacted(payload),
            };
            self.send(session, delivery, Some(frame_kind)).await;
        }
    }
}

impl ClaudeSessionStream {
    /// Notes the uuid the session's own `/compact` is written under, before the write, so the
    /// stream knows that command's turn when Claude Code starts it.
    pub(crate) fn expect_compaction_command(&self, command_uuid: Uuid) {
        let mut reading = lock(&self.compaction);
        reading.command_uuid = Some(command_uuid);
        reading.is_command_turn = false;
    }

    /// Whether the session's own `/compact` is still outstanding: written and its turn not yet
    /// ended, or ended and that end not yet taken by the turn's settlement.
    pub(crate) fn is_compaction_command_outstanding(&self) -> bool {
        let reading = lock(&self.compaction);
        reading.command_uuid.is_some() || reading.has_command_turn_ended
    }

    /// Whether a lead `result` naming `result_input_uuid` as its turn's input is the session's own
    /// `/compact`'s, naming the uuid the command was written under.
    pub(super) fn is_compaction_command_result(&self, result_input_uuid: Option<Uuid>) -> bool {
        let Some(command_uuid) = lock(&self.compaction).command_uuid else {
            return false;
        };
        result_input_uuid == Some(command_uuid)
    }

    /// Forgets the session's own `/compact`, whose text never reached Claude Code.
    pub(crate) fn forget_compaction_command(&self) {
        let mut reading = lock(&self.compaction);
        reading.command_uuid = None;
        reading.is_command_turn = false;
    }

    /// Whether the session's own `/compact`'s turn is open: Claude Code started it or a
    /// `system/init` named it, and its `result` is not yet read.
    pub(super) fn is_compaction_command_turn_open(&self) -> bool {
        lock(&self.compaction).is_command_turn
    }

    /// Whether the lead `system/init` in `text`, not yet read for the compaction, opens the
    /// session's own `/compact`'s turn: Claude Code reported that command started, or the frame
    /// names its uuid.
    pub(crate) fn is_compaction_command_init(&self, text: &str) -> bool {
        let (command_uuid, is_command_turn) = {
            let reading = lock(&self.compaction);
            (reading.command_uuid, reading.is_command_turn)
        };
        command_uuid.is_some_and(|command_uuid| {
            is_command_turn
                || read_frame_members(text)
                    .is_some_and(|members| is_named_by_init(&members, command_uuid))
        })
    }

    /// Whether a frame of `kind`, with `members` and, for a `result`, `result_input_uuid` as its
    /// turn's input, belongs to the session's own `/compact`'s turn: a `system/init` naming its
    /// uuid opens that turn too, dropping words another turn left, and the `result` naming it, by
    /// the rule the reader frees the command's hold by, closes it and marks that the turn settling
    /// next is the command's.
    pub(super) fn read_compaction_command_turn(
        &self,
        kind: &ClaudeWireFrameKind,
        members: &Map<String, Value>,
        result_input_uuid: Option<Uuid>,
    ) -> bool {
        let mut reading = lock(&self.compaction);
        let Some(command_uuid) = reading.command_uuid else {
            return false;
        };
        if *kind == ClaudeWireFrameKind::SystemInit
            && !reading.is_command_turn
            && is_named_by_init(members, command_uuid)
        {
            reading.compact_error = None;
            reading.command_answer = None;
            reading.is_command_turn = true;
        }
        if !kind.is_result() {
            return reading.is_command_turn;
        }
        let is_command_result = result_input_uuid == Some(command_uuid);
        if is_command_result {
            reading.command_uuid = None;
            reading.is_command_turn = false;
            reading.has_command_turn_ended = true;
        }
        is_command_result
    }

    /// How the session's own `/compact` ended without compacting, where the turn settling now is
    /// that command's, `None` for any other turn: a failed compaction's `compact_error` where the
    /// turn carried one, else Claude Code's answer to the command, its `Error: ` or `API Error: `
    /// lead-in taken off; nothing to compact where those words say so. Read at every turn's end:
    /// the command's turn that a `result` naming no uuid left open keeps its words for the
    /// `completed` or `cancelled` that closes it, and any other turn's words go, so none reach a
    /// later turn.
    pub(crate) fn take_compaction_turn_end(&self) -> Option<CompactionTurnEnd> {
        let stated = {
            let mut reading = lock(&self.compaction);
            if !std::mem::take(&mut reading.has_command_turn_ended) {
                if !reading.is_command_turn {
                    reading.compact_error = None;
                    reading.command_answer = None;
                }
                return None;
            }
            let compact_error = reading.compact_error.take();
            let command_answer = reading.command_answer.take();
            compact_error.or(command_answer)
        };
        let Some(stated) = stated else {
            return Some(CompactionTurnEnd::default());
        };
        let words = CLAUDE_FAILURE_LEAD_INS
            .iter()
            .find_map(|lead_in| stated.strip_prefix(*lead_in))
            .unwrap_or(stated.as_str());
        let unstopped = words.trim().trim_end_matches('.');
        Some(CompactionTurnEnd {
            is_nothing_to_compact: CLAUDE_NOTHING_TO_COMPACT.contains(&unstopped),
            detail: read_provider_words(words),
        })
    }
}

// Whether a `system/init`'s `members` name `command_uuid` among the messages its turn takes.
fn is_named_by_init(members: &Map<String, Value>, command_uuid: Uuid) -> bool {
    init_inputs(members)
        .iter()
        .filter_map(Value::as_str)
        .any(|named| names_compaction_command(named, command_uuid))
}

fn init_inputs(members: &Map<String, Value>) -> &[Value] {
    members
        .get("user_message_uuids")
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice)
}
