//! The transcript rows a Codex turn's items become: each tool call's start and end, a file change's
//! patches with their counts, and the pieces of the reasoning, the reply and the plan. The
//! daemon's tools keep their server names on the transcript as they do on the approval card.

use std::borrow::Cow;
use std::path::PathBuf;

use serde_json::value::to_raw_value;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::callback_tool::BROWSER_CALL_PAGE_TOOL;
use sidekicks_contracts::event::declared_variants::{
    ProviderBlock, RunAgentOutputPayload, ToolActivityPayload,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::tool_call::{AppToolFamily, ToolCallActionKind, ToolCallId};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::record_reading::ReorderItemId;
use sidekicks_provider::driver::reorder_buffer::{ReorderBufferedEvent, ReorderPairingRole};
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::port::running_command_publisher::ProviderCommandOutcome;
use sidekicks_provider::port::tool_traces::ToolTrace;
use sidekicks_provider::record_readers::{read_count, read_non_empty_string, read_present_member};
use sidekicks_provider::run::delivery::{
    DeliveryBinding, DeliveryOperation, InboundDelivery, LateAppendableRow,
};
use sidekicks_provider::tool_call_action::{
    argument_part, compose_tool_call_action, daemon_tool_family, is_own_tool_name,
    tool_argument_summary, tool_word,
};
use sidekicks_provider::tool_server_name::{
    DAEMON_DEFERRED_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAME,
};
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::transcript::whole_patch::{omitted_patches_of, stored_patch_files_body};

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    AGENT_MESSAGE_ITEM_TYPE, COLLAB_AGENT_TOOL_CALL_ITEM_TYPE, COMMAND_EXECUTION_ITEM_TYPE,
    DYNAMIC_TOOL_CALL_ITEM_TYPE, EXITED_REVIEW_MODE_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE,
    IMAGE_GENERATION_ITEM_TYPE, IMAGE_VIEW_ITEM_TYPE, MCP_TOOL_CALL_ITEM_TYPE, PLAN_ITEM_TYPE,
    REASONING_ITEM_TYPE, SLEEP_ITEM_TYPE, WEB_SEARCH_ITEM_TYPE,
};
use crate::delivery::commands::read_command_result;
use crate::delivery::patches::read_codex_patch_files;
use crate::delivery::tool_call_action::{
    ToolRowPhase, read_codex_action_arguments, read_codex_tool_call_action,
};

/// The `subAgentActivity` kind that announces a spawned helper; `interacted`, `interrupted` and
/// `completed` follow it.
pub(crate) const CODEX_SPAWNED_ACTIVITY_KIND: &str = "started";

/// The `subAgentActivity` kind a message to a helper puts on its sender's turn.
pub(crate) const CODEX_INTERACTED_ACTIVITY_KIND: &str = "interacted";

/// The v1 helper tool that spawns a helper.
pub(crate) const CODEX_SPAWN_AGENT_TOOL: &str = "spawnAgent";

/// The helper tool a conversation waits on its helpers with.
pub(crate) const CODEX_WAIT_AGENT_TOOL: &str = "wait";

/// The item types that are a tool call, each with what its start and its end carry.
const CODEX_TOOL_ITEM_TYPES: [&str; 9] = [
    IMAGE_GENERATION_ITEM_TYPE,
    SLEEP_ITEM_TYPE,
    COMMAND_EXECUTION_ITEM_TYPE,
    FILE_CHANGE_ITEM_TYPE,
    MCP_TOOL_CALL_ITEM_TYPE,
    DYNAMIC_TOOL_CALL_ITEM_TYPE,
    COLLAB_AGENT_TOOL_CALL_ITEM_TYPE,
    WEB_SEARCH_ITEM_TYPE,
    IMAGE_VIEW_ITEM_TYPE,
];

/// A tool item's end that is a failure rather than a result.
pub(crate) const CODEX_FAILED_ITEM_STATUSES: [&str; 2] = ["failed", "declined"];

/// The run a turn's rows and flags belong to, the agent whose run it is, and the run's binding.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "each member is an id, named for what it identifies"
)]
pub(crate) struct CodexRowRun {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The run.
    pub(crate) run_id: RunId,
    /// The agent whose run it is.
    pub(crate) agent_id: AgentId,
    /// The binding the run's deliveries go on.
    pub(crate) binding_id: RuntimeBindingId,
}

/// A provider operation a row opens or continues, owned until the row is dispatched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexRowOperation {
    /// Native item and server, even when the server has no display label.
    pub(crate) item: ReorderItemId,
    /// Whether this is the operation's first delivery.
    pub(crate) is_opening: bool,
}

/// What a row is written as: a row that takes the stamp when late, or a reasoning update.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "only unmatched completions wait in the bounded reorder buffer, \
              and boxing Late would allocate for every message and tool event"
)]
pub(crate) enum CodexRow {
    /// A row the run engine stamps when it is late.
    Late(LateAppendableRow),
    /// A piece of the reasoning, whose text is the row's body.
    Thinking(RunAgentOutputPayload),
}

/// One row bound for the run engine, on the binding its run is attributed on.
#[derive(Debug)]
pub(crate) struct CodexRowDelivery {
    /// The binding.
    pub(crate) binding_id: RuntimeBindingId,
    /// The provider operation, where the row belongs to one.
    pub(crate) operation: Option<CodexRowOperation>,
    /// The row.
    pub(crate) row: CodexRow,
    /// The prose the row carries, stored beside its payload.
    pub(crate) body: Option<String>,
    /// The provider frame the row came from.
    pub(crate) method: &'static str,
}

/// One row read from an item, with how the reorder buffer pairs it.
pub(crate) type CodexItemRow = ReorderBufferedEvent<CodexRowDelivery>;

/// The opening facts needed to enrich a tool row without retaining its input.
#[derive(Clone, Copy)]
pub(crate) struct OpeningAction {
    /// The operation already shown on the row.
    pub(super) kind: ToolCallActionKind,
    /// Whether the opening already named the subject.
    pub(super) has_subject: bool,
}

/// The row type a streamed or finished piece of prose is written as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexProseRowType {
    /// A reply, a review's report or a plan: `agent.message.sent`.
    Message,
    /// The reasoning: `agent.thinking.updated`.
    Thinking,
}

impl CodexProseRowType {
    /// The recorded row that covers this item's start, deltas and completion on replay.
    pub(crate) const fn event_type(self) -> SessionEventType {
        match self {
            Self::Message => SessionEventType::AgentMessageSent,
            Self::Thinking => SessionEventType::AgentThinkingUpdated,
        }
    }
}

/// Separates consecutive nonempty public summary parts, live and on the completed item.
pub(crate) const SUMMARY_SEPARATOR: &str = "\n\n";

/// The prose a finished item carries and the row it is written as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexItemProse {
    /// The row type.
    pub(crate) row_type: CodexProseRowType,
    /// The whole text.
    pub(crate) text: String,
}

/// The provider's internal identity and the separate display facts available on this item.
struct CodexToolName<'item> {
    raw: Cow<'item, str>,
    own: Option<&'item str>,
    server_label: Option<&'item str>,
    is_daemon: bool,
}

impl CodexRowDelivery {
    /// The invocation a reviewer flag or a deferred completion can refer to.
    pub(crate) fn invocation(&self) -> Option<&ToolActivityPayload> {
        match &self.row {
            CodexRow::Late(LateAppendableRow::AgentToolCallInvoked(payload)) => Some(payload),
            CodexRow::Late(_) | CodexRow::Thinking(_) => None,
        }
    }

    /// The operation and subject availability on a live or recorded invocation.
    pub(crate) fn opening_action(&self) -> Option<OpeningAction> {
        let action = self.invocation()?.action.as_ref()?;
        Some(OpeningAction {
            kind: action.kind,
            has_subject: action.subject.is_some(),
        })
    }
}

impl CodexRow {
    /// The run engine's delivery the row goes out as on `binding_id`, carrying `body` and
    /// borrowing the key of `operation`.
    pub(crate) fn into_inbound(
        self,
        binding_id: RuntimeBindingId,
        operation: Option<&CodexRowOperation>,
        body: Option<String>,
    ) -> InboundDelivery<'_> {
        let binding = DeliveryBinding {
            binding_id,
            operation: operation.map(|operation| DeliveryOperation {
                correlation_key: &operation.item.provider_id,
                is_opening: operation.is_opening,
            }),
        };
        match self {
            Self::Thinking(payload) => InboundDelivery::ThinkingUpdate {
                binding,
                payload,
                content: body.unwrap_or_default(),
            },
            Self::Late(row) => InboundDelivery::SessionRow {
                binding,
                row,
                content: body,
            },
        }
    }
}

/// Whether an item is one of the tool calls a turn's rows show.
pub(crate) fn is_codex_tool_item(item: &Map<String, Value>) -> bool {
    item_type(item).is_some_and(|item_type| CODEX_TOOL_ITEM_TYPES.contains(&item_type))
}

/// The item's `type`, when it carries one as text.
pub(crate) fn item_type(item: &Map<String, Value>) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

/// The item an `item/started` or `item/completed` frame carries.
pub(crate) fn read_codex_frame_item(params: &Map<String, Value>) -> Option<&Map<String, Value>> {
    params.get("item").and_then(Value::as_object)
}

/// Opens a tool call and records what it does. Non-tools and invalid call IDs open nothing,
/// including when reading a saved turn without the live frame router.
pub(crate) fn read_codex_tool_start_row(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    line_shells: &[PathBuf],
    method: &'static str,
) -> Option<CodexItemRow> {
    if !is_codex_tool_item(item) {
        return None;
    }
    let payload = tool_activity(item, run, line_shells, ToolRowPhase::Opening)?;
    let tool_call_id = payload.tool_call_id.as_ref()?.as_str();
    let key = item_key(run.run_id, tool_call_id, item);
    Some(ReorderBufferedEvent {
        tool_call_id: Some(key.clone()),
        pairing_role: ReorderPairingRole::Initiation,
        event: CodexRowDelivery {
            binding_id: run.binding_id.clone(),
            operation: Some(CodexRowOperation {
                item: key,
                is_opening: true,
            }),
            row: CodexRow::Late(LateAppendableRow::AgentToolCallInvoked(payload)),
            body: stringify(read_invocation_member(item)),
            method,
        },
    })
}

/// A terminal failure, including a helper call interrupted by its caller.
pub(crate) fn read_tool_failure_status(item: &Map<String, Value>) -> Option<&str> {
    read_non_empty_string(item, "status").filter(|status| {
        CODEX_FAILED_ITEM_STATUSES.contains(status)
            || (item_type(item) == Some(COLLAB_AGENT_TOOL_CALL_ITEM_TYPE)
                && *status == "interrupted")
    })
}

/// The row a completed tool item becomes, its result or its failure; any other item adds none.
/// The end can name a missing subject or report that a search opened a page.
pub(crate) fn read_codex_item_completed_row(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    method: &'static str,
    duration_ms: Option<SafeInt<0>>,
    opening: Option<OpeningAction>,
    line_shells: &[PathBuf],
) -> Option<CodexItemRow> {
    if !is_codex_tool_item(item) {
        return None;
    }
    let phase = ToolRowPhase::Ending(opening);
    let mut payload = tool_activity(item, run, line_shells, phase)?;
    let item_id = payload.tool_call_id.as_ref()?.as_str().to_owned();
    let failure_status = read_tool_failure_status(item);
    let is_failed = failure_status.is_some()
        || match item_type(item)? {
            COMMAND_EXECUTION_ITEM_TYPE => matches!(
                read_command_result(item),
                (_, Some(ProviderCommandOutcome::Failed))
            ),
            MCP_TOOL_CALL_ITEM_TYPE => read_present_member(item, "error").is_some(),
            DYNAMIC_TOOL_CALL_ITEM_TYPE => item.get("success") == Some(&Value::Bool(false)),
            IMAGE_GENERATION_ITEM_TYPE => read_present_member(item, "failure").is_some(),
            _ => false,
        };
    payload.duration_ms = duration_ms;
    // A fileChange reports files and status. Its structured changes are never printed output.
    let result = if item_type(item) == Some(FILE_CHANGE_ITEM_TYPE) {
        if is_failed {
            None
        } else {
            let files = read_codex_patch_files(item);
            (!files.is_empty()).then(|| {
                payload.omitted_patches = BoundedVec::new(omitted_patches_of(&files));
                stored_patch_files_body(&files, "")
            })
        }
    } else {
        read_result_body(
            item,
            payload
                .action
                .as_ref()
                .and_then(|action| action.app_tool_family),
        )
    };
    let (row, body) = if is_failed {
        (
            LateAppendableRow::AgentToolCallFailed(payload.into_failed(None)),
            result
                .filter(|text| !text.is_empty())
                .or_else(|| failure_status.map(str::to_owned)),
        )
    } else {
        (LateAppendableRow::AgentToolCallCompleted(payload), result)
    };
    let key = item_key(run.run_id, &item_id, item);
    Some(ReorderBufferedEvent {
        tool_call_id: Some(key.clone()),
        pairing_role: ReorderPairingRole::Completion,
        event: CodexRowDelivery {
            binding_id: run.binding_id.clone(),
            operation: Some(CodexRowOperation {
                item: key,
                is_opening: false,
            }),
            row: CodexRow::Late(row),
            body,
            method,
        },
    })
}

/// Elapsed milliseconds, as reported or measured across the item. A sleep's `durationMs` is
/// its requested delay, which can be interrupted.
pub(crate) fn read_duration_ms(
    item: &Map<String, Value>,
    started_at_ms: Option<u64>,
    completed_at_ms: Option<u64>,
) -> Option<SafeInt<0>> {
    if item_type(item) != Some(SLEEP_ITEM_TYPE)
        && let Some(duration) = read_count(item, "durationMs")
    {
        return SafeInt::new(duration);
    }
    read_count(item, "startedAtMs")
        .or(started_at_ms)
        .zip(read_count(item, "completedAtMs").or(completed_at_ms))
        .and_then(|(start, end)| end.checked_sub(start))
        .and_then(SafeInt::new)
}

/// The prose a finished item carries and the row it is written as: a reply, a review's report or
/// a plan as a message, the reasoning as a thinking update; `None` for any other item.
pub(crate) fn read_codex_item_prose(item: &Map<String, Value>) -> Option<CodexItemProse> {
    let message = |member: &str| {
        item.get(member)
            .and_then(Value::as_str)
            .map(|text| CodexItemProse {
                row_type: CodexProseRowType::Message,
                text: text.to_owned(),
            })
    };
    match item_type(item)? {
        REASONING_ITEM_TYPE => Some(CodexItemProse {
            row_type: CodexProseRowType::Thinking,
            text: read_reasoning_text(item).unwrap_or_default(),
        }),
        AGENT_MESSAGE_ITEM_TYPE | PLAN_ITEM_TYPE => message("text"),
        EXITED_REVIEW_MODE_ITEM_TYPE => message("review"),
        _ => None,
    }
}

/// One piece of an item's prose as its row, keyed by the item it came from; `None` for an item id
/// the transcript cannot hold.
pub(crate) fn compose_codex_prose_piece(
    run: &CodexRowRun,
    item_id: &str,
    row_type: CodexProseRowType,
    piece: String,
    method: &'static str,
) -> Option<CodexItemRow> {
    let payload = RunAgentOutputPayload {
        session_id: run.session_id,
        provider_message_id: event_text(item_id)?,
        content_type: None,
        content_length: None,
        content_encoding: None,
        run_id: run.run_id,
        // An item is a message of one block, so its id alone names the block.
        provider_block: Some(ProviderBlock::new(0, 1).expect("block 0 of response 1 is a block")),
        origin: None,
        source_epoch: None,
        source_position: None,
    };
    let row = match row_type {
        CodexProseRowType::Message => CodexRow::Late(LateAppendableRow::AgentMessageSent(payload)),
        CodexProseRowType::Thinking => CodexRow::Thinking(payload),
    };
    Some(ReorderBufferedEvent {
        tool_call_id: None,
        pairing_role: ReorderPairingRole::Unpaired,
        event: CodexRowDelivery {
            binding_id: run.binding_id.clone(),
            operation: None,
            row,
            body: Some(piece),
            method,
        },
    })
}

/// Text an event field holds, cut to the field's cap; `None` for text that is blank or holds NUL.
pub(crate) fn event_text(text: &str) -> Option<FreeFormText<EVENT_FIELD_MAX_LEN>> {
    FreeFormText::new(cut_to_code_points(text, EVENT_FIELD_MAX_LEN).to_owned()).ok()
}

/// The trace of a finished tool item of `session_id`: the member it carries its arguments in as
/// its arguments, `null` where it carries none, and the whole finished item as its result; `None`
/// for an item that is no tool call or names no id.
pub(crate) fn read_codex_tool_trace(
    item: &Map<String, Value>,
    session_id: SessionId,
) -> Option<ToolTrace> {
    let tool_call_id = read_non_empty_string(item, "id")?;
    if !is_codex_tool_item(item) {
        return None;
    }
    Some(ToolTrace {
        session_id,
        provider: DESCRIPTOR.provider_id(),
        tool_call_id: tool_call_id.to_owned(),
        tool_name: read_tool_name(item).raw.into_owned(),
        arguments: to_raw_value(read_invocation_member(item).unwrap_or(&Value::Null))
            .expect("a JSON value writes as JSON"),
        result: to_raw_value(item).expect("a JSON object writes as JSON"),
    })
}

/// A recorded native send is a receipt. It neither opens a call nor starts a child turn.
pub(crate) fn recorded_interaction(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    sender: &str,
) -> Option<(ToolActivityPayload, String)> {
    let call = read_non_empty_string(item, "id")?;
    let receipt = super::children::later_runs::HelperReceipt::interaction(item, call, sender, run)?;
    let mut payload = tool_activity(item, run, &[], ToolRowPhase::Ending(None))?;
    payload.tool_word = tool_word(CODEX_INTERACTED_ACTIVITY_KIND);
    Some((payload, receipt.path?))
}

fn tool_activity(
    item: &Map<String, Value>,
    run: &CodexRowRun,
    line_shells: &[PathBuf],
    phase: ToolRowPhase,
) -> Option<ToolActivityPayload> {
    // A truncated ID could close another call with the same prefix.
    let tool_call_id = ToolCallId::new(read_non_empty_string(item, "id")?.to_owned()).ok()?;
    let name = read_tool_name(item);
    let tool_name = event_text(&name.raw).or_else(|| event_text(item_type(item)?))?;
    let (word, mut action) = read_codex_tool_call_action(item, name.own, line_shells, phase);
    if name.is_daemon
        && let Some(own) = name.own
    {
        let family = daemon_tool_family(own);
        // A terminal page can begin at the result. Keep the verified family even
        // when the completion has nothing new to add to the opening's subject.
        if family == Some(AppToolFamily::Session) && action.is_none() {
            action = compose_tool_call_action(ToolCallActionKind::Tool, own);
        }
        if let Some(action) = &mut action {
            action.app_tool_family = family;
        }
    }
    let mcp_server_label = name.server_label.and_then(argument_part);
    let tool_argument_summary = match item_type(item)? {
        MCP_TOOL_CALL_ITEM_TYPE if name.is_daemon && name.own == Some(BROWSER_CALL_PAGE_TOOL) => {
            let input = read_invocation_member(item);
            let name = input
                .and_then(|value| value.get("name"))
                .and_then(Value::as_str)
                .and_then(tool_word);
            let arguments = input
                .and_then(|value| value.get("arguments"))
                .and_then(tool_argument_summary);
            BoundedVec::new(
                name.into_iter()
                    .chain(arguments.into_iter().flat_map(BoundedVec::into_vec))
                    .take(EVENT_FIELD_MAX_LEN)
                    .collect(),
            )
        }
        MCP_TOOL_CALL_ITEM_TYPE
        | DYNAMIC_TOOL_CALL_ITEM_TYPE
        | COLLAB_AGENT_TOOL_CALL_ITEM_TYPE
        | SLEEP_ITEM_TYPE => read_invocation_member(item).and_then(tool_argument_summary),
        WEB_SEARCH_ITEM_TYPE if word.is_none() => None,
        _ => read_codex_action_arguments(item),
    };
    Some(ToolActivityPayload {
        session_id: run.session_id,
        run_id: run.run_id,
        tool_word: word,
        task_list: None,
        advisor: None,
        mcp_server_label,
        tool_argument_summary,
        tool_name,
        tool_call_id: Some(tool_call_id),
        task_id: None,
        duration_ms: None,
        omitted_patches: None,
        patch_output: None,
        action,
        content_length: None,
        content_encoding: None,
        source_epoch: None,
        source_position: None,
    })
}

/// Pair start, completion and timing by the same provider identity.
pub(crate) fn item_key(run: RunId, id: &str, item: &Map<String, Value>) -> ReorderItemId {
    ReorderItemId::new(run, id).on_server(item_server(item))
}

/// Codex supplies the actual server only on MCP items. A dynamic tool's
/// namespace, display name or arguments cannot identify a server.
fn item_server(item: &Map<String, Value>) -> Option<&str> {
    if item_type(item) == Some(MCP_TOOL_CALL_ITEM_TYPE) {
        read_non_empty_string(item, "server")
    } else {
        None
    }
}

/// The server label retained by an invocation in the session log.
pub(crate) fn recorded_server(item: &Map<String, Value>) -> Option<&str> {
    read_tool_name(item).server_label
}

/// Only a daemon call needs qualification. Never form another qualified ID from an existing
/// one or from a wire kind standing in for a missing tool name.
fn read_tool_name(item: &Map<String, Value>) -> CodexToolName<'_> {
    let kind = item_type(item).unwrap_or_default();
    let supplied = match kind {
        MCP_TOOL_CALL_ITEM_TYPE
        | DYNAMIC_TOOL_CALL_ITEM_TYPE
        | COLLAB_AGENT_TOOL_CALL_ITEM_TYPE => read_non_empty_string(item, "tool"),
        _ => Some(kind),
    };
    let own = supplied.filter(|name| is_own_tool_name(name));
    let server = item_server(item);
    let mut raw = Cow::Borrowed(supplied.unwrap_or(kind));
    let is_daemon = matches!(
        server,
        Some(DAEMON_TOOL_SERVER_NAME | DAEMON_DEFERRED_TOOL_SERVER_NAME)
    );
    if is_daemon && let Some((server, tool)) = server.zip(own) {
        raw = Cow::Owned(compose_tool_server_tool_name(server, tool));
    }
    CodexToolName {
        raw,
        own,
        server_label: server.filter(|_| !is_daemon),
        is_daemon,
    }
}

// A member as the row's prose: text as it is, any other value as its JSON, none when absent.
fn stringify(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other @ (Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Some(other.to_string())
        }
    }
}

// The member a tool item carries its call's arguments in.
fn read_invocation_member(item: &Map<String, Value>) -> Option<&Value> {
    item.get(match item_type(item)? {
        COMMAND_EXECUTION_ITEM_TYPE => "command",
        FILE_CHANGE_ITEM_TYPE => "changes",
        WEB_SEARCH_ITEM_TYPE => {
            // Keep page URLs, find patterns and multiple queries when present.
            return item
                .get("action")
                .filter(|action| {
                    ["url", "pattern", "queries", "query"]
                        .into_iter()
                        .any(|key| action.get(key).is_some_and(|value| !value.is_null()))
                })
                .or_else(|| item.get("query"));
        }
        IMAGE_VIEW_ITEM_TYPE => "path",
        IMAGE_GENERATION_ITEM_TYPE => "inputImages",
        COLLAB_AGENT_TOOL_CALL_ITEM_TYPE => "prompt",
        SLEEP_ITEM_TYPE => "durationMs",
        _ => "arguments",
    })
}

// The output or the result or error a tool returned.
fn read_result_body(item: &Map<String, Value>, family: Option<AppToolFamily>) -> Option<String> {
    match item_type(item)? {
        COMMAND_EXECUTION_ITEM_TYPE => stringify(item.get("aggregatedOutput")),
        MCP_TOOL_CALL_ITEM_TYPE => {
            if let Some(error) = read_present_member(item, "error") {
                return stringify(Some(error));
            }
            let result = item.get("result")?;
            // Our session server sends its entire reply in one text block. Keep
            // the literal output (including addresses and cursors) so live and
            // recorded reads number and page the same bytes as the answer.
            if family == Some(AppToolFamily::Session)
                && let Some(result) = result.as_object()
                && read_present_member(result, "structuredContent").is_none()
                && let Some(content) = result.get("content").and_then(Value::as_array)
                && let [block] = content.as_slice()
                && block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = block.get("text").and_then(Value::as_str)
            {
                return Some(text.to_owned());
            }
            stringify(Some(result))
        }
        DYNAMIC_TOOL_CALL_ITEM_TYPE => stringify(item.get("contentItems")),
        WEB_SEARCH_ITEM_TYPE => stringify(item.get("results")),
        IMAGE_GENERATION_ITEM_TYPE => stringify(
            read_present_member(item, "failure")
                .or_else(|| read_present_member(item, "savedPath"))
                .or_else(|| read_present_member(item, "fileId"))
                .or_else(|| item.get("result")),
        ),
        COLLAB_AGENT_TOOL_CALL_ITEM_TYPE => stringify(
            item.get("agentsStates")
                .filter(|value| value.as_object().is_some_and(|states| !states.is_empty())),
        ),
        _ => None,
    }
}

// Only the public summary is displayable. The separate content field is private.
fn read_reasoning_text(item: &Map<String, Value>) -> Option<String> {
    let parts: Vec<&str> = item
        .get("summary")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join(SUMMARY_SEPARATOR))
}

/// A run on a fresh session, agent and binding, for a test's rows.
#[cfg(test)]
pub(crate) fn test_row_run() -> CodexRowRun {
    use sidekicks_contracts::wire::id::mint_uuid_v7;

    CodexRowRun {
        session_id: SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id"),
        run_id: RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id"),
        agent_id: AgentId::try_from(mint_uuid_v7()).expect("a minted UUID is an agent id"),
        binding_id: RuntimeBindingId::new(mint_uuid_v7().to_string())
            .expect("a UUID is a binding id"),
    }
}
