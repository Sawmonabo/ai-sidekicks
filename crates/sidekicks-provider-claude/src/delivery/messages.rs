//! Read assistant text, thinking and calls, and user results with any file patches.
//! Unknown blocks and unrelated malformed fields leave the other rows intact.

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use jiff::Timestamp;
use serde::de::{IgnoredAny, SeqAccess};
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use sidekicks_contracts::event::declared_variants::{
    AdvisorCall, ProviderBlock, RunAgentOutputPayload, ToolCallEndCause,
};
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::failure_cause::{RunFailureCause, RunRefusedOrigin};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::record_reading::ReorderItemId;
use sidekicks_provider::driver::reorder_buffer::ReorderPairingRole;
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::port::tool_traces::{ToolTrace, ToolTraces, record_tool_traces};
use sidekicks_provider::run::delivery::{DeliveryOperation, LateAppendableRow};
use sidekicks_provider::tool_call_action::tool_duration_ms;
use sidekicks_provider::tool_call_arguments::{KeptToolCallArguments, ToolCallArgumentStore};
use sidekicks_provider::{lenient_object, skip_other_shapes};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::transcript::whole_patch::{WholePatchFile, omitted_patches_of};

use crate::DESCRIPTOR;
use crate::delivery::file_tool_writes::{ClaudeFileTool, ClaudeFileToolWrites};
use crate::delivery::mcp_tasks::ClaudeToolServerTasks;
use crate::delivery::patches::read_claude_patch_file;
use crate::delivery::peer_arrival::{ClaudeMessageOrigin, read_boxed_origin};
use crate::delivery::tool_call_action::ClaudeToolHeading;
use crate::delivery::turn_readings::ClaudeTaskTool;
use crate::run::routes::ClaudeBoundRun;
use crate::session::transport::declarations::ClaudeMcpToolCalls;

mod advisor;
mod helper_calls;
mod text;

pub(crate) use self::helper_calls::{ClaudeHelperToolCall, ClaudeHelperToolCalls};

/// A field of a transcript row, as the event's cap holds it.
type EventText = FreeFormText<EVENT_FIELD_MAX_LEN>;

/// The members of an `assistant` or `user` frame the stream reads, the frame parsed once.
#[derive(Deserialize)]
pub(crate) struct ClaudeMessageFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<ClaudeMessage>,
    #[serde(default, alias = "advisorModel", deserialize_with = "read_lenient")]
    advisor_model: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    uuid: Option<String>,
    #[serde(rename = "mergedSendUuids", default, deserialize_with = "read_lenient")]
    pub(super) merged_send_uuids: Option<LenientList<String>>,
    /// A lone tool's structured result, in the stream or the saved conversation.
    #[serde(default, alias = "toolUseResult")]
    tool_use_result: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    error: Option<String>,
    #[serde(rename = "isReplay", default, deserialize_with = "read_lenient")]
    is_replay: Option<bool>,
    #[serde(rename = "isSynthetic", default, deserialize_with = "read_lenient")]
    is_synthetic: Option<bool>,
    #[serde(rename = "isMeta", default, deserialize_with = "read_lenient")]
    is_meta: Option<bool>,
    #[serde(rename = "isSidechain", default, deserialize_with = "read_lenient")]
    is_sidechain: Option<bool>,
    #[serde(default)]
    parent_tool_use_id: Option<IgnoredAny>,
    // Boxed, so a frame that is no peer message stays small.
    #[serde(default, deserialize_with = "read_boxed_origin")]
    origin: Option<Box<ClaudeMessageOrigin>>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    content: Option<ClaudeMessageContent>,
    #[serde(default, deserialize_with = "read_lenient")]
    model: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    stop_reason: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    stop_details: Option<ClaudeStopDetails>,
}

// A message's content: Claude Code writes a message of its own making as one string, any other as
// a list of blocks.
enum ClaudeMessageContent {
    Text(String),
    // The blocks that read, and how many the list held.
    Blocks(Vec<ClaudeContentBlock>, u64),
}

// Reads a `ClaudeMessageContent` from a JSON string or array and skips any other shape.
struct ClaudeMessageContentVisitor;

impl<'de> serde::de::Visitor<'de> for ClaudeMessageContentVisitor {
    type Value = Option<ClaudeMessageContent>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
        Ok(Some(ClaudeMessageContent::Text(text.to_owned())))
    }

    // Each block read keeps its index in the list, which a block left out still counts.
    fn visit_seq<A: SeqAccess<'de>>(self, mut blocks: A) -> Result<Self::Value, A::Error> {
        let mut read = Vec::new();
        let mut index = 0;
        while let Some(block) = blocks.next_element::<LenientElement<ClaudeContentBlock>>()? {
            read.extend(block.0.map(|block| ClaudeContentBlock { index, ..block }));
            index += 1;
        }
        Ok(Some(ClaudeMessageContent::Blocks(read, index)))
    }

    skip_other_shapes!(
        visit_bool(bool),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_unit()
    );
    skip_other_shapes!(@map);
}

impl Lenient for ClaudeMessageContent {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Self>, D::Error> {
        deserializer.deserialize_any(ClaudeMessageContentVisitor)
    }
}

// What the safety check that refused a message says of it.
#[derive(Deserialize)]
struct ClaudeStopDetails {
    #[serde(default, deserialize_with = "read_lenient")]
    explanation: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    category: Option<String>,
}

// Every member a content block of either frame carries that a row reads, and its index in the
// message's content.
#[derive(Deserialize)]
struct ClaudeContentBlock {
    #[serde(skip)]
    index: u64,
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    block_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    thinking: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    text: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default)]
    input: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(default)]
    content: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    is_error: Option<bool>,
}

lenient_object!(
    ClaudeMessageFrame,
    ClaudeMessage,
    ClaudeStopDetails,
    ClaudeContentBlock
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallOrigin {
    Tool,
    Server,
    Ambiguous,
}

/// The unpaired call, including its original run even after a background handoff.
pub(crate) struct ClaudeOpenToolCall {
    origin: CallOrigin,
    /// The provider message that opened this call, when it supplied a bounded id.
    pub(super) message_id: Option<EventText>,
    tool_name: EventText,
    pub(super) heading: ClaudeToolHeading,
    run: ClaudeBoundRun,
    started_at: Option<Timestamp>,
    // The call's arguments as Claude Code sent them, moved off its frame and kept until its trace
    // takes them; none on an opening rebuilt from the session's log.
    arguments: Option<KeptToolCallArguments>,
}

/// How a tool call ended: with its result, or failed, with why when no result came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeToolCallOutcome {
    /// It answered.
    Completed,
    /// It failed.
    Failed {
        /// Why it ended with no result, where none came.
        end_cause: Option<ToolCallEndCause>,
    },
}

/// One row read off a message frame, with how it pairs in the reorder buffer.
pub(crate) struct ClaudeMessageRow {
    /// The tool call the row belongs to, `None` on a thinking or text row.
    pub(crate) tool_call_id: Option<ReorderItemId>,
    /// Where the row stands in its call's pair.
    pub(crate) pairing_role: ReorderPairingRole,
    /// The row and its stored body.
    pub(crate) row: ClaudeMessageRowKind,
}

/// A message frame's row: a thinking summary, which takes its own drop-when-full append, or a
/// row that takes the stamp when late, with its body.
pub(crate) enum ClaudeMessageRowKind {
    /// An assistant's thinking summary and its text.
    Thinking {
        /// The row's payload, without the stamp.
        payload: RunAgentOutputPayload,
        /// The summary.
        content: String,
    },
    /// A message, a tool call or a tool result.
    Session {
        /// The row.
        row: LateAppendableRow,
        /// Its stored body.
        body: ClaudeMessageBody,
    },
}

/// A row's stored body: text, or a file-changing call's whole patch, which the patch read pages.
pub(crate) enum ClaudeMessageBody {
    /// The provider disclosed no readable body.
    Absent,
    /// The message's text, the call's input as JSON, or the result's words.
    Text(String),
    /// The change and any words the tool returned separately from the structured patch.
    Patch {
        /// The changed file.
        file: WholePatchFile,
        /// The result's printed text, possibly empty.
        output: String,
    },
}

/// The rows of one `user` frame of the lead, the tool calls it answered with an error and the
/// held calls it answered with a stand-in. A result naming a call the lead never started carries
/// no row, since no tool is named.
pub(crate) struct ClaudeUserFrameReading {
    /// The rows.
    pub(crate) rows: Vec<ClaudeMessageRow>,
    /// Each call Claude Code answered with an error, by its id, with the words it sent the model.
    pub(crate) failed_results: Vec<(String, String)>,
    /// Each held call's stand-in result, by the call's id, with the stand-in's words.
    pub(crate) held_stand_ins: Vec<(String, String)>,
    /// The trace of each call the frame answered, while `Record traces` is on.
    pub(crate) traces: Vec<ClaudeKeptTrace>,
}

/// How one tool call closes in its session, failed or completed, with its stored body.
pub(crate) struct ClaudeToolCallClose {
    /// The session.
    pub(crate) session_id: SessionId,
    /// Whether the call failed.
    pub(crate) is_error: bool,
    /// The result's words and any patch.
    pub(crate) body: ClaudeMessageBody,
}

/// A call's trace whose arguments are still kept, in memory or on disk, until it is recorded.
pub(crate) struct ClaudeKeptTrace {
    session_id: SessionId,
    call_id: String,
    tool_name: String,
    arguments: KeptToolCallArguments,
    result: Box<RawValue>,
}

impl ClaudeMessageRow {
    /// The provider operation the row belongs to: its tool call, opened by its invocation.
    pub(crate) fn operation(&self) -> Option<DeliveryOperation<'_>> {
        self.tool_call_id.as_ref().map(|id| DeliveryOperation {
            correlation_key: &id.provider_id,
            is_opening: self.pairing_role == ReorderPairingRole::Initiation,
        })
    }
}

impl ClaudeOpenToolCall {
    /// A call of `tool_name` that `run` started at `started_at`, on the wall clock.
    pub(crate) fn new(
        tool_name: EventText,
        run: ClaudeBoundRun,
        started_at: impl Into<Option<Timestamp>>,
    ) -> Self {
        Self {
            origin: CallOrigin::Tool,
            message_id: None,
            heading: ClaudeToolHeading::from_name(tool_name.as_str()),
            tool_name,
            run,
            started_at: started_at.into(),
            arguments: None,
        }
    }

    /// The trace of this call, `call_id` on `session_id`, closing with the result body `result`
    /// gives, its arguments moved out, so a call is traced once; `None` for a call that holds no
    /// arguments, rebuilt from the log or already traced.
    pub(crate) fn take_trace(
        &mut self,
        session_id: SessionId,
        call_id: &str,
        result: impl FnOnce() -> Box<RawValue>,
    ) -> Option<ClaudeKeptTrace> {
        let arguments = self.arguments.take()?;
        Some(ClaudeKeptTrace {
            session_id,
            call_id: call_id.to_owned(),
            tool_name: self.tool_name.as_str().to_owned(),
            arguments,
            result: result(),
        })
    }

    /// The same opening without its arguments, which stay with this one.
    pub(crate) fn without_arguments(&self) -> Self {
        Self {
            origin: self.origin,
            message_id: self.message_id.clone(),
            tool_name: self.tool_name.clone(),
            heading: self.heading.clone(),
            run: self.run.clone(),
            started_at: self.started_at,
            arguments: None,
        }
    }

    /// The run that started the call, and its binding.
    pub(crate) fn run(&self) -> &ClaudeBoundRun {
        &self.run
    }

    /// Only an unambiguous client-side MCP opening can follow a background task.
    pub(super) fn is_mcp(&self) -> bool {
        self.origin == CallOrigin::Tool
            && self.tool_name.as_str().starts_with(TOOL_SERVER_TOOL_PREFIX)
    }

    /// The called tool's name.
    pub(crate) fn tool_name(&self) -> &EventText {
        &self.tool_name
    }
}

impl ClaudeMessageFrame {
    /// The id of the message an `assistant` frame is a piece of: its `message.id`, shared by every
    /// frame of that message, else the frame's own `uuid`, as Claude Code keys a message with none.
    pub(crate) fn provider_message_id(&self) -> Option<&str> {
        self.message
            .as_ref()
            .and_then(|message| message.id.as_deref())
            .filter(|id| !id.is_empty())
            .or_else(|| self.uuid.as_deref().filter(|uuid| !uuid.is_empty()))
    }

    /// The frame's own `uuid`, where it carries one.
    pub(crate) fn uuid(&self) -> Option<&str> {
        self.uuid.as_deref().filter(|uuid| !uuid.is_empty())
    }

    /// Each tool call the frame starts: its id, its tool's name and its input, unread.
    pub(crate) fn tool_uses(&self) -> impl Iterator<Item = (&str, &str, Option<&RawValue>)> {
        self.blocks().iter().filter_map(|block| {
            if block.block_type.as_deref() != Some("tool_use") {
                return None;
            }
            Some((
                block.id.as_deref().filter(|id| !id.is_empty())?,
                block.name.as_deref()?,
                block.input.as_deref(),
            ))
        })
    }

    /// Each tool result the frame carries: the call it answers and whether Claude Code marked it
    /// an error.
    pub(crate) fn tool_results(&self) -> impl Iterator<Item = (&str, bool)> {
        self.blocks().iter().filter_map(|block| {
            if block.block_type.as_deref() != Some("tool_result") {
                return None;
            }
            Some((
                block.tool_use_id.as_deref().filter(|id| !id.is_empty())?,
                block.is_error == Some(true),
            ))
        })
    }

    /// Where a `user` frame's message came from, where Claude Code says.
    pub(crate) fn origin(&self) -> Option<&ClaudeMessageOrigin> {
        self.origin.as_deref()
    }

    /// The error an `assistant` frame names, where Claude Code set one.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref().filter(|error| !error.is_empty())
    }

    /// Whether a `user` frame is Claude Code's echo of a message it took off its input: a replay
    /// that answers no helper's call, since a helper's replay was never handed to it.
    pub(crate) fn is_taken_echo(&self) -> bool {
        self.is_replay == Some(true) && self.parent_tool_use_id.is_none()
    }

    /// Whether a `user` frame is one Claude Code made up itself, such as a stop hook's feedback.
    pub(crate) fn is_synthetic(&self) -> bool {
        self.is_synthetic == Some(true)
    }

    /// Whether a `user` frame is a meta message Claude Code wrote, such as a deferred goal check's
    /// check-in.
    pub(crate) fn is_meta(&self) -> bool {
        self.is_meta == Some(true)
    }

    /// Whether Claude Code wrote an `assistant` frame's message itself, no model answering, as a
    /// command's answer or an API error: it names the model `<synthetic>`.
    pub(crate) fn is_written_by_claude_code(&self) -> bool {
        self.message
            .as_ref()
            .is_some_and(|message| message.model.as_deref() == Some("<synthetic>"))
    }

    /// The refusal an `assistant` frame's message ends on (`stop_reason` `refusal`), with the
    /// model that refused and its check's category and explanation; Claude Code sends it whether
    /// or not a `model_refusal_no_fallback` frame follows.
    pub(crate) fn refusal(&self) -> Option<RunFailureCause> {
        let message = self.message.as_ref()?;
        if message.stop_reason.as_deref() != Some("refusal") {
            return None;
        }
        let model = message.model.as_deref().filter(|model| !model.is_empty())?;
        let details = message.stop_details.as_ref();
        let detail = |read: fn(&ClaudeStopDetails) -> Option<&String>| {
            details
                .and_then(read)
                .map(String::as_str)
                .filter(|text| !text.is_empty())
        };
        Some(RunFailureCause::Refused {
            origin: RunRefusedOrigin::Provider,
            model: FreeFormText::new(model.to_owned()).ok()?,
            sentence: None,
            explanation: detail(|details| details.explanation.as_ref())
                .and_then(read_provider_words),
            safety_category: detail(|details| details.category.as_ref())
                .and_then(|category| FreeFormText::new(category.to_owned()).ok()),
        })
    }

    /// Claude Code's structured result of the frame's one tool result, where it carries one.
    pub(crate) fn tool_use_result(&self) -> Option<&RawValue> {
        let mut results = self.tool_results();
        match (results.next(), results.next()) {
            (Some(_), None) => self.tool_use_result.as_deref(),
            (Some(_), Some(_)) | (None, _) => None,
        }
    }

    fn blocks(&self) -> &[ClaudeContentBlock] {
        match self
            .message
            .as_ref()
            .and_then(|message| message.content.as_ref())
        {
            Some(ClaudeMessageContent::Blocks(blocks, _)) => blocks,
            Some(ClaudeMessageContent::Text(_)) | None => &[],
        }
    }

    fn blocks_mut(&mut self) -> &mut [ClaudeContentBlock] {
        match self
            .message
            .as_mut()
            .and_then(|message| message.content.as_mut())
        {
            Some(ClaudeMessageContent::Blocks(blocks, _)) => blocks,
            Some(ClaudeMessageContent::Text(_)) | None => &mut [],
        }
    }
}

/// Map the lead's assistant blocks in order. Keep each opening on its run and its live
/// arguments for tracing. Repeated frames may fill a missing fact on the same call.
pub(crate) fn read_claude_assistant_rows(
    frame: &mut ClaudeMessageFrame,
    session_id: SessionId,
    run: &ClaudeBoundRun,
    open_tool_calls: &mut HashMap<String, ClaudeOpenToolCall>,
    mut live: Option<(&ToolCallArgumentStore, &mut ClaudeToolServerTasks)>,
    own_names: &ClaudeMcpToolCalls,
    now: Option<Timestamp>,
) -> Vec<ClaudeMessageRow> {
    let run_id = run.run_id;
    let mut rows = Vec::new();
    let message_id = frame.provider_message_id().and_then(event_text);
    let provider_message_id = message_id.clone().unwrap_or_else(|| {
        EventText::new(mint_uuid_v7().to_string()).expect("a uuid is a field's text")
    });
    let output_payload = |index: u64| RunAgentOutputPayload {
        session_id,
        provider_message_id: provider_message_id.clone(),
        content_type: None,
        run_id,
        provider_block: Some(
            ProviderBlock::new(index, 1).expect("a held block's index is a safe integer"),
        ),
        origin: None,
        source_epoch: None,
        source_position: None,
        content_length: None,
        content_encoding: None,
    };
    let advisor_model = frame
        .advisor_model
        .take()
        .and_then(|id| EventText::new(id).ok());
    for block in frame.blocks_mut() {
        let block_type = block.block_type.as_deref();
        // A redacted block carries no text, so it has no row.
        if block_type == Some("thinking")
            && let Some(thinking) = block.thinking.as_ref().filter(|text| !text.is_empty())
        {
            rows.push(unpaired(ClaudeMessageRowKind::Thinking {
                payload: output_payload(block.index),
                content: thinking.clone(),
            }));
            continue;
        }
        if block_type == Some("text")
            && let Some(text) = block.text.as_ref().filter(|text| !text.is_empty())
        {
            rows.push(unpaired(ClaudeMessageRowKind::Session {
                row: LateAppendableRow::AgentMessageSent(output_payload(block.index)),
                body: ClaudeMessageBody::Text(text.clone()),
            }));
            continue;
        }
        if block_type == Some("advisor_tool_result") {
            rows.extend(advisor::close(
                block,
                session_id,
                run,
                open_tool_calls,
                advisor_model.as_ref(),
                now,
            ));
            continue;
        }
        let Some(origin) = call_origin(block) else {
            continue;
        };
        let (Some(tool_call_id), Some(tool_name)) = (
            block
                .id
                .as_ref()
                .and_then(|id| ToolCallId::new(id.clone()).ok()),
            block.name.as_ref().and_then(|name| event_text(name)),
        ) else {
            continue;
        };
        let call_id = tool_call_id.as_str();
        let own_name = own_names
            .get(call_id)
            .and_then(Option::as_ref)
            .map(|tool| &tool.name);
        let is_advisor = origin == CallOrigin::Server && tool_name.as_str() == "advisor";
        let held = live.as_mut().and_then(|(_, tasks)| {
            tasks.held_call_mut(call_id, run, message_id.as_ref().map(EventText::as_str))
        });
        if let Some(opened) = held.or_else(|| open_tool_calls.get_mut(call_id)) {
            // The same provider message may be replayed after another run takes the turn.
            let repeated = message_id.is_some() && opened.message_id == message_id;
            if (opened.run() != run && !repeated)
                || opened.tool_name != tool_name
                || opened.origin != origin
            {
                opened.origin = CallOrigin::Ambiguous;
                continue;
            }
            // A repeated frame may add metadata, but must not reset timing or replace arguments.
            if tool_name.as_str().starts_with(TOOL_SERVER_TOOL_PREFIX) {
                opened.heading.enrich_mcp(own_name, block.input.as_deref());
            } else if is_advisor
                && let Some(call) = &mut opened.heading.advisor
                && call.model.is_none()
            {
                call.model.clone_from(&advisor_model);
            }
            continue;
        }
        let call_id = call_id.to_owned();
        let input = block
            .input
            .as_deref()
            .map_or(ClaudeMessageBody::Absent, |input| {
                ClaudeMessageBody::Text(input.get().to_owned())
            });
        let mut opened = ClaudeOpenToolCall::new(tool_name, run.clone(), now);
        opened.origin = origin;
        opened.message_id.clone_from(&message_id);
        if origin == CallOrigin::Tool {
            opened.heading.task_tool = ClaudeTaskTool::read(opened.tool_name.as_str());
        } else if is_advisor {
            opened.heading.advisor = Some(AdvisorCall {
                model: advisor_model.clone(),
                outcome: None,
            });
        }
        let action = opened
            .heading
            .read(&opened.tool_name, own_name, block.input.as_deref());
        let activity = opened.heading.activity(
            session_id,
            run_id,
            opened.tool_name.clone(),
            tool_call_id,
            None,
            Some(action),
        );
        opened.arguments = live
            .as_ref()
            .map(|(store, _)| store.keep(take_raw_value(&mut block.input)));
        open_tool_calls.insert(call_id.clone(), opened);
        rows.push(ClaudeMessageRow {
            tool_call_id: Some(ReorderItemId::new(run_id, call_id)),
            pairing_role: ReorderPairingRole::Initiation,
            row: ClaudeMessageRowKind::Session {
                row: LateAppendableRow::AgentToolCallInvoked(activity),
                body: input,
            },
        });
    }
    rows
}

/// Pair each user result with its opening, settling file writes and keeping the raw result
/// for active traces. A background task's stand-in leaves its call open.
pub(crate) fn read_claude_user_rows(
    frame: &ClaudeMessageFrame,
    session_id: SessionId,
    open_tool_calls: &mut HashMap<String, ClaudeOpenToolCall>,
    live: Option<(&ClaudeToolServerTasks, &ClaudeFileToolWrites)>,
    now: Option<Timestamp>,
    is_tracing: bool,
) -> ClaudeUserFrameReading {
    let mut reading = ClaudeUserFrameReading {
        rows: Vec::new(),
        failed_results: Vec::new(),
        held_stand_ins: Vec::new(),
        traces: Vec::new(),
    };
    let results: Vec<&ClaudeContentBlock> = frame
        .blocks()
        .iter()
        .filter(|block| block.block_type.as_deref() == Some("tool_result"))
        .collect();
    let is_lone_result = results.len() == 1;
    for block in results {
        let Some(call_id) = block.tool_use_id.as_ref().filter(|id| !id.is_empty()) else {
            continue;
        };
        let text = text::read_tool_result_text(block.content.as_deref());
        if !open_tool_calls.contains_key(call_id)
            && live.is_some_and(|(tasks, _)| tasks.holds_call(call_id))
        {
            reading.held_stand_ins.push((call_id.clone(), text));
            continue;
        }
        if open_tool_calls.get(call_id).is_some_and(|call| {
            call.origin == CallOrigin::Ambiguous || call.heading.advisor.is_some()
        }) {
            continue;
        }
        let is_error = block.is_error == Some(true);
        if is_error {
            reading.failed_results.push((call_id.clone(), text.clone()));
        }
        let opened = open_tool_calls.remove(call_id);
        let file_tool = opened
            .as_ref()
            .and_then(|opened| ClaudeFileTool::of(opened.tool_name.as_str()));
        // Claude Code's structured result rides the frame beside a lone tool result, read once
        // for the patch and the file tool's write.
        let reads_structured_result = !is_error
            && is_lone_result
            && (file_tool.is_some() || live.is_some_and(|(_, writes)| writes.is_open(call_id)));
        let tool_use_result: Option<serde_json::Value> = if reads_structured_result {
            frame
                .tool_use_result
                .as_deref()
                .and_then(|result| serde_json::from_str(result.get()).ok())
        } else {
            None
        };
        if let Some((_, file_tool_writes)) = live {
            file_tool_writes.settle_result(
                session_id,
                call_id,
                is_error,
                is_lone_result,
                tool_use_result.as_ref(),
            );
        }
        let Some(mut opened) = opened else {
            continue;
        };
        let patch = file_tool
            .zip(tool_use_result.as_ref())
            .and_then(|(tool, result)| read_claude_patch_file(tool, result));
        if is_tracing
            && let Some(trace) = opened.take_trace(session_id, call_id, || {
                read_raw_value(block.content.as_deref())
            })
        {
            reading.traces.push(trace);
        }
        let closed = ClaudeToolCallClose {
            session_id,
            is_error,
            body: match patch {
                Some(file) => ClaudeMessageBody::Patch { file, output: text },
                None => ClaudeMessageBody::Text(text),
            },
        };
        reading
            .rows
            .extend(close_claude_tool_call(opened, call_id, closed, now));
    }
    reading
}

// The row that closes `opened`, the call `call_id`, on the run that started it, timed from its
// start to `now`, a completion carrying a patch naming its file in `omittedPatches`; `None` for an
// id no row can carry.
fn close_claude_tool_call(
    opened: ClaudeOpenToolCall,
    call_id: &str,
    closed: ClaudeToolCallClose,
    now: Option<Timestamp>,
) -> Option<ClaudeMessageRow> {
    let outcome = if closed.is_error {
        ClaudeToolCallOutcome::Failed { end_cause: None }
    } else {
        ClaudeToolCallOutcome::Completed
    };
    let run_id = opened.run().run_id;
    let mut row = close_opened_call(opened, call_id, None, closed.session_id, outcome, now)?;
    if let (
        LateAppendableRow::AgentToolCallCompleted(activity),
        ClaudeMessageBody::Patch { file, .. },
    ) = (&mut row, &closed.body)
    {
        activity.omitted_patches = BoundedVec::new(omitted_patches_of(std::slice::from_ref(file)));
    }
    Some(ClaudeMessageRow {
        tool_call_id: Some(ReorderItemId::new(run_id, call_id)),
        pairing_role: ReorderPairingRole::Completion,
        row: ClaudeMessageRowKind::Session {
            row,
            body: closed.body,
        },
    })
}

/// The row that closes `opened`, the call `call_id`, on the run that started it with `outcome`,
/// timed from its start to `now` and carrying no body; `None` for an id no row can carry.
pub(crate) fn close_opened_call(
    opened: ClaudeOpenToolCall,
    call_id: &str,
    task_id: Option<String>,
    session_id: SessionId,
    outcome: ClaudeToolCallOutcome,
    now: impl Into<Option<Timestamp>>,
) -> Option<LateAppendableRow> {
    let tool_call_id = ToolCallId::new(call_id.to_owned()).ok()?;
    let duration_ms = opened
        .started_at
        .zip(now.into())
        .and_then(|(start, end)| tool_duration_ms(start, end));
    let mut activity = opened.heading.activity(
        session_id,
        opened.run().run_id,
        opened.tool_name,
        tool_call_id,
        duration_ms,
        None,
    );
    activity.task_id = task_id.map(EventText::new).transpose().ok()?;
    Some(match outcome {
        ClaudeToolCallOutcome::Completed => LateAppendableRow::AgentToolCallCompleted(activity),
        ClaudeToolCallOutcome::Failed { end_cause } => {
            LateAppendableRow::AgentToolCallFailed(activity.into_failed(end_cause))
        }
    })
}

fn unpaired(row: ClaudeMessageRowKind) -> ClaudeMessageRow {
    ClaudeMessageRow {
        tool_call_id: None,
        pairing_role: ReorderPairingRole::Unpaired,
        row,
    }
}

// A provider's id or name as a row's field; one the field cannot hold reads as absent.
fn event_text(text: &str) -> Option<EventText> {
    EventText::new(text.to_owned()).ok()
}

fn call_origin(block: &ClaudeContentBlock) -> Option<CallOrigin> {
    match block.block_type.as_deref()? {
        "tool_use" => Some(CallOrigin::Tool),
        "server_tool_use" => Some(CallOrigin::Server),
        _ => None,
    }
}

impl ClaudeKeptTrace {
    // The trace, its arguments read back; `None`, logged, for arguments the disk cannot give back.
    async fn read(self) -> Option<ToolTrace> {
        let arguments = self
            .arguments
            .read()
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    session_id = %self.session_id,
                    tool_use_id = %self.call_id,
                    error = error as &(dyn Error + 'static),
                    "a Claude Code tool call's arguments could not be read back from disk, so the \
                     call is not traced"
                );
            })
            .ok()?;
        Some(ToolTrace {
            session_id: self.session_id,
            provider: DESCRIPTOR.provider_id(),
            tool_call_id: self.call_id,
            tool_name: self.tool_name,
            arguments,
            result: self.result,
        })
    }
}

/// Records each of `traces` in order through `tool_traces`, its arguments read back first; one
/// whose arguments the disk cannot give back is logged and not recorded.
pub(crate) async fn record_claude_traces(
    tool_traces: &PortRegistration<Arc<dyn ToolTraces>>,
    traces: impl IntoIterator<Item = ClaudeKeptTrace>,
) {
    let mut read = Vec::new();
    for trace in traces {
        read.extend(trace.read().await);
    }
    record_tool_traces(tool_traces, read).await;
}

// A member the frame carried, word for word; `null` where the frame left it out.
fn read_raw_value(member: Option<&RawValue>) -> Box<RawValue> {
    member.unwrap_or(RawValue::NULL).to_owned()
}

// A member moved off the frame, word for word; `null` where the frame left it out.
fn take_raw_value(member: &mut Option<Box<RawValue>>) -> Box<RawValue> {
    member.take().unwrap_or_else(|| RawValue::NULL.to_owned())
}
