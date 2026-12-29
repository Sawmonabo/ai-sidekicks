//! The routing facts of one stream frame Claude Code writes on its output: its kind, the helper it
//! came from, a helper's start, move to the background and end, the tool calls a `user` frame's
//! results answer, the `SendMessage` calls and MCP tool calls an assistant frame
//! makes, an assistant message's usage with what prices its request, a result's own usage and cost
//! per model, the message whose turn it ends, command transitions, the `system/init` declaration
//! with its MCP servers and memory stores, a later whole `/` list, the compaction boundary, and a
//! start-up hook's start or end. The frame is untrusted, so it is read once into a struct naming
//! only these members. Malformed routing identities reject the frame. Other malformed members
//! read as absent. A `result`'s cost per model is its `model_usage_since_last_result`,
//! each model's counts and cost since the process's previous result. Only the pricing identity
//! for that same model is read from `modelUsage`, whose totals can include earlier sessions.

use std::collections::HashMap;
use std::fmt;
use std::marker::PhantomData;

use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::McpToolName;
use sidekicks_contracts::run::queue::MessageContent;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::driver::command_sandbox::{SandboxReadiness, SandboxRefusal};
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
use sidekicks_provider::mcp::tool_name::TOOL_SERVER_TOOL_PREFIX;
use sidekicks_provider::record_readers::filter_non_empty;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_provider::{lenient_object, skip_other_shapes};
use uuid::Uuid;

use crate::delivery::commands::{CLAUDE_HELPER_TASK_TYPE, ClaudeListedTask};
use crate::event_normalizer::{
    ClaudeHelperOutcome, ClaudeSubagentLifecycleSignal, ClaudeSubagentSignal,
    compose_claude_wire_frame_kind, is_claude_result_frame_kind,
};
use crate::hooks::registration::CLAUDE_MESSAGE_TOOL_NAME;
use crate::session::process::ClaudeProcessListener;
use crate::session::transport::declarations::{
    ClaudeCommandDrop, ClaudeCommandLifecycle, ClaudeCommandState,
    ClaudeCompactionBoundaryObservation, ClaudeCumulativeUsageObservation,
    ClaudeFastModeDeclaration, ClaudeHandshakeDeclaration, ClaudeHelperCounts,
    ClaudeHelperTaskRuns, ClaudeInboundFrameObservation, ClaudeMcpTool, ClaudeMcpToolCalls,
    ClaudeMessageRequestFacts, ClaudeMessageUsageObservation, ClaudeModelCost,
};
use crate::spawn::launch::initialize_reply::{ClaudeCommandRows, read_command_rows};
use crate::tools::normalize_claude_mcp_server_init_census;

// The `inference_geo` words that name no region: `global`, and `not_available`, which Claude Code
// sends on most requests and prices at the base rate.
const CLAUDE_NO_REGION_WORDS: [&str; 2] = ["global", "not_available"];

// The hook events whose run Claude Code reports while it starts, which `initialize`'s wait does
// not count.
const CLAUDE_STARTUP_HOOK_EVENTS: [&str; 2] = ["SessionStart", "Setup"];

/// A start-up hook's run as one frame reports it, by the hook's id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeStartupHookChange {
    /// A `SessionStart` or `Setup` hook began.
    Started(String),
    /// A hook ended; it counts only when its start was counted.
    Ended(String),
}

/// One stream frame, read once: what routes it, and what the process's own reader needs.
#[derive(Deserialize)]
pub(crate) struct ClaudeStreamFrameRead {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    frame_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    subtype: Option<String>,
    #[serde(rename = "permissionMode", default, deserialize_with = "read_lenient")]
    permission_mode: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    parent_tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    user_message_uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    command_uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    state: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    task_id: Option<String>,
    #[serde(default)]
    task_type: Option<String>,
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tasks: Option<LenientList<LenientElement<ClaudeListedTask>>>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    parent_task_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    subagent_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    description: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    prompt: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    is_backgrounded: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    patch: Option<ClaudeTaskPatch>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<ClaudeFrameMessage>,
    #[serde(default, alias = "toolUseResult", deserialize_with = "read_lenient")]
    tool_use_result: Option<ClaudeAgentResult>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_meta: Option<LenientList<ClaudeToolUseMetadata>>,
    #[serde(default, deserialize_with = "read_lenient")]
    usage: Option<ClaudeTokenUsage>,
    #[serde(default, deserialize_with = "read_command_rows")]
    commands: Option<ClaudeCommandRows>,
    #[serde(default, deserialize_with = "read_command_names")]
    slash_commands: Option<Vec<String>>,
    #[serde(default, deserialize_with = "read_command_names")]
    skills: Option<Vec<String>>,
    #[serde(default, deserialize_with = "read_command_names")]
    terminal_slash_commands: Option<Vec<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    capabilities: Option<LenientList<String>>,
    #[serde(default)]
    mcp_servers: Option<Value>,
    #[serde(default)]
    mcp_server_errors: Option<Value>,
    #[serde(default, deserialize_with = "read_lenient")]
    memory_paths: Option<ClaudeMemoryPaths>,
    #[serde(default, deserialize_with = "read_lenient")]
    sandbox_enabled: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    startup_failure_reason: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    errors: Option<LenientList<String>>,
    #[serde(default, deserialize_with = "read_lenient")]
    fast_mode_state: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    fast_mode_disabled_reason: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    compact_metadata: Option<ClaudeCompactMetadata>,
    #[serde(default, deserialize_with = "read_lenient")]
    hook_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    hook_event: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    model_usage_since_last_result: Option<ClaudeModelUsage<ClaudeModelUsageEntry>>,
    #[serde(rename = "modelUsage", default, deserialize_with = "read_lenient")]
    model_usage: Option<ClaudeModelUsage<ClaudePricingIdentity>>,
}

// The entries of a model map that read as objects, in the frame's order.
struct ClaudeModelUsage<T>(Vec<(String, T)>);

#[derive(Deserialize)]
struct ClaudePricingIdentity {
    #[serde(rename = "canonicalModel", default, deserialize_with = "read_lenient")]
    canonical_model: Option<String>,
}

// One model's entry: its counts, its cost and that cost's basis.
#[derive(Deserialize)]
struct ClaudeModelUsageEntry {
    #[serde(rename = "canonicalModel", default, deserialize_with = "read_lenient")]
    canonical_model: Option<String>,
    #[serde(rename = "inputTokens", default)]
    input_tokens: Option<Box<RawValue>>,
    #[serde(rename = "cacheReadInputTokens", default)]
    cache_read_input_tokens: Option<Box<RawValue>>,
    #[serde(rename = "cacheCreationInputTokens", default)]
    cache_creation_input_tokens: Option<Box<RawValue>>,
    #[serde(rename = "outputTokens", default)]
    output_tokens: Option<Box<RawValue>>,
    #[serde(rename = "webSearchRequests", default)]
    web_search_requests: Option<Box<RawValue>>,
    #[serde(rename = "costUSD", default, deserialize_with = "read_lenient")]
    cost_usd: Option<f64>,
    #[serde(rename = "costBasis", default, deserialize_with = "read_cost_basis")]
    cost_basis: Option<String>,
}

// Only omission means list pricing. A malformed basis cannot authorize a reported amount.
fn read_cost_basis<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Some(
        String::read(deserializer)?.unwrap_or_else(|| "unknown".to_owned()),
    ))
}

// A message as its frame carries it: an assistant message's id, model and usage so far, and the
// blocks of either.
#[derive(Deserialize)]
struct ClaudeFrameMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    model: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    usage: Option<ClaudeTokenUsage>,
    #[serde(default, deserialize_with = "read_lenient")]
    content: Option<LenientList<ClaudeContentBlock>>,
}

/// Original MCP tool names, keyed by block ID on a live or recorded assistant message.
#[derive(Deserialize)]
pub(super) struct ClaudeToolUseMetadata {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_mcp_tool_name")]
    tool_name: Option<McpToolName>,
}

fn read_mcp_tool_name<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<McpToolName>, D::Error> {
    Ok(String::read(input)?.and_then(|name| McpToolName::new(name).ok()))
}

// A content block, read only for a tool call's id and tool and a tool result's call; the result's
// own content and the call's input are skipped unread, since either can be a whole file.
#[derive(Deserialize)]
struct ClaudeContentBlock {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    block_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    is_error: Option<bool>,
}

// Only an Agent result with a matching foreground call can attest to a helper's outcome.
#[derive(Deserialize)]
struct ClaudeAgentResult {
    #[serde(rename = "agentId", default, deserialize_with = "read_lenient")]
    agent_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
    #[serde(rename = "totalTokens", default, deserialize_with = "read_lenient")]
    total_tokens: Option<u64>,
    #[serde(
        rename = "totalToolUseCount",
        default,
        deserialize_with = "read_lenient"
    )]
    tool_uses: Option<u64>,
}

// The memory store folders a `system/init` frame names.
#[derive(Deserialize)]
struct ClaudeMemoryPaths {
    #[serde(default, deserialize_with = "read_lenient")]
    auto: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    team: Option<String>,
}

// The counts a `compact_boundary` frame states of its compaction.
#[derive(Deserialize)]
struct ClaudeCompactMetadata {
    #[serde(default)]
    pre_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    post_tokens: Option<Box<RawValue>>,
}

// What a `task_updated` frame changes of its task.
#[derive(Deserialize)]
struct ClaudeTaskPatch {
    #[serde(default, deserialize_with = "read_lenient")]
    is_backgrounded: Option<bool>,
    #[serde(default, deserialize_with = "read_lenient")]
    status: Option<String>,
}

// A message's or a turn's token counts, each member as sent, and what prices a message's request.
#[derive(Deserialize)]
struct ClaudeTokenUsage {
    #[serde(default, deserialize_with = "read_lenient")]
    total_tokens: Option<u64>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_uses: Option<u64>,
    #[serde(default)]
    input_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    cache_read_input_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    cache_creation_input_tokens: Option<Box<RawValue>>,
    #[serde(default)]
    output_tokens: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    speed: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    inference_geo: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    cache_creation: Option<ClaudeCacheCreation>,
    #[serde(default, deserialize_with = "read_lenient")]
    server_tool_use: Option<ClaudeServerToolUse>,
}

// The cache write by lifetime, read only for its longer-lifetime part.
#[derive(Deserialize)]
struct ClaudeCacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: Option<Box<RawValue>>,
}

// The server tools a message ran, read only for its web searches.
#[derive(Deserialize)]
struct ClaudeServerToolUse {
    #[serde(default)]
    web_search_requests: Option<Box<RawValue>>,
}

lenient_object!(
    ClaudeStreamFrameRead,
    ClaudeFrameMessage,
    ClaudeContentBlock,
    ClaudeAgentResult,
    ClaudeToolUseMetadata,
    ClaudeTaskPatch,
    ClaudeCompactMetadata,
    ClaudeMemoryPaths,
    ClaudeTokenUsage,
    ClaudeCacheCreation,
    ClaudeServerToolUse,
    ClaudeModelUsageEntry,
    ClaudePricingIdentity
);

// Reads a `ClaudeModelUsage` from a JSON object and skips any other shape.
struct ClaudeModelUsageVisitor<T>(PhantomData<T>);

impl<'de, T: Lenient> Visitor<'de> for ClaudeModelUsageVisitor<T> {
    type Value = Option<ClaudeModelUsage<T>>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some((model, entry)) = map.next_entry::<String, LenientElement<T>>()? {
            entries.extend(entry.0.map(|entry| (model, entry)));
        }
        Ok(Some(ClaudeModelUsage(entries)))
    }

    skip_other_shapes!(
        visit_bool(bool),
        visit_str(&str),
        visit_i64(i64),
        visit_u64(u64),
        visit_f64(f64),
        visit_unit()
    );
    skip_other_shapes!(@seq);
}

impl<T: Lenient> Lenient for ClaudeModelUsage<T> {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Self>, D::Error> {
        deserializer.deserialize_any(ClaudeModelUsageVisitor(PhantomData))
    }
}

// A queued or unrecognized status does not authorize any transition.
fn read_command_lifecycle(
    command_uuid: Option<String>,
    state: Option<&str>,
) -> Option<ClaudeCommandLifecycle> {
    let command_uuid = filter_non_empty(command_uuid)?;
    let state = match state? {
        "started" => ClaudeCommandState::Started,
        "completed" => ClaudeCommandState::Completed,
        "discarded" => ClaudeCommandState::Dropped(ClaudeCommandDrop::Discarded),
        "refused" => ClaudeCommandState::Dropped(ClaudeCommandDrop::Refused),
        "cancelled" => ClaudeCommandState::Dropped(ClaudeCommandDrop::Cancelled),
        _ => return None,
    };
    Some(ClaudeCommandLifecycle {
        command_uuid,
        state,
    })
}

impl ClaudeStreamFrameRead {
    /// Only the explicit, structured startup refusal disables the sandbox.
    pub(crate) fn sandbox_refusal(&self) -> Option<SandboxRefusal> {
        let reason = self.startup_failure_reason.as_deref()?;
        if !self.is_lead()
            || self.frame_type() != "result"
            || self.subtype.as_deref() != Some("error_during_execution")
            || reason != "sandbox_required_unavailable"
        {
            return None;
        }
        let words = self
            .errors
            .as_ref()
            .and_then(|errors| {
                errors
                    .0
                    .iter()
                    .find(|line| !line.trim().is_empty())
                    .map(String::as_str)
            })
            .unwrap_or(reason);
        SandboxReadiness::refused(words)
            .reason()
            .or_else(|| SandboxReadiness::refused(reason).reason())
    }

    /// Read a frame only when its caller and invocation can be routed safely.
    pub(crate) fn read(text: &str) -> Option<Self> {
        let mut deserializer = serde_json::Deserializer::from_str(text);
        let mut frame = <Self as Lenient>::read(&mut deserializer).ok()??;
        deserializer.end().ok()?;
        // Null is the lead. A supplied blank id must never fall back to the lead
        // or to the unnumbered invocation of a different task.
        if [&frame.agent_id, &frame.parent_tool_use_id, &frame.run_id]
            .into_iter()
            .any(|id| id.as_ref().is_some_and(|s| s.trim().is_empty()))
        {
            return None;
        }
        if frame.resets_conversation() {
            frame.subtype = None;
        }
        Some(frame)
    }

    fn is_lead(&self) -> bool {
        self.agent_id.is_none() && self.parent_tool_use_id.is_none()
    }

    /// The trigger is informational. Any lead reset invalidates the old input pipe.
    pub(crate) fn resets_conversation(&self) -> bool {
        self.is_lead() && self.frame_type() == "conversation_reset"
    }

    /// This exit report may refer to a transcript from before a reset.
    pub(crate) fn reports_lost_writes(&self) -> bool {
        self.is_lead()
            && self.frame_type() == "system"
            && self.subtype.as_deref() == Some("session_writes_lost")
    }

    /// The frame's `type`, empty when it names none.
    pub(crate) fn frame_type(&self) -> &str {
        self.frame_type.as_deref().unwrap_or_default()
    }

    /// A helper's reports never alter the lead. Update both send guards before
    /// recording, admission or routing can wait.
    pub(crate) fn report_declarations(&self, listener: &dyn ClaudeProcessListener) {
        if !self.is_lead() || self.frame_type() != "system" {
            return;
        }
        if matches!(self.subtype.as_deref(), Some("init" | "status"))
            && let Some(word) = filter_non_empty(self.permission_mode.as_deref())
        {
            let kind = compose_claude_wire_frame_kind(self.frame_type(), self.subtype.as_deref());
            listener.note_permission_mode(word, &kind);
        }
        match self.subtype.as_deref() {
            Some("init") => {
                if let Some(commands) = listener.commands() {
                    commands.observe(
                        self.slash_commands.as_deref(),
                        self.skills.as_deref(),
                        self.terminal_slash_commands.as_deref(),
                    );
                }
            }
            Some("commands_changed") => {
                if let Some(commands) = listener.commands() {
                    commands.replace(self.commands.clone().unwrap_or_default());
                }
            }
            _ => {}
        }
    }

    /// The start-up hook run the frame reports, if it reports one.
    pub(crate) fn startup_hook_change(&self) -> Option<ClaudeStartupHookChange> {
        if self.frame_type() != "system" {
            return None;
        }
        let hook_id = filter_non_empty(self.hook_id.clone())?;
        match self.subtype.as_deref() {
            Some("hook_started")
                if self
                    .hook_event
                    .as_deref()
                    .is_some_and(|event| CLAUDE_STARTUP_HOOK_EVENTS.contains(&event)) =>
            {
                Some(ClaudeStartupHookChange::Started(hook_id))
            }
            Some("hook_response") => Some(ClaudeStartupHookChange::Ended(hook_id)),
            Some(_) | None => None,
        }
    }

    /// One assistant message's reported figures, shared by live delivery and history.
    pub(crate) fn message_usage(&self) -> Option<ClaudeMessageUsageObservation> {
        if self.frame_type() != "assistant" || self.subtype.is_some() {
            return None;
        }
        let message = self.message.as_ref()?;
        let usage = message.usage.as_ref()?;
        Some(ClaudeMessageUsageObservation {
            message_id: filter_non_empty(message.id.clone())?,
            counts: read_token_counts(usage)?,
            request: read_request_facts(message.model.as_deref(), usage),
        })
    }

    /// The observation the session routes the frame by. A helper's own frames carry its id as
    /// `agent_id`, the id its `task_started` registered. A frame naming only the parent call
    /// needs that registration to identify the helper. A `result` reports its turn's own
    /// `usage`. Routing folds it into the thread's sum of its messages.
    pub(crate) fn into_observation(mut self) -> ClaudeInboundFrameObservation {
        let frame_kind =
            compose_claude_wire_frame_kind(self.frame_type(), self.subtype.as_deref()).into_owned();
        let cumulative_usage = is_claude_result_frame_kind(&frame_kind)
            .then(|| self.usage.as_ref().and_then(read_token_counts))
            .flatten()
            .map(|cumulative| ClaudeCumulativeUsageObservation {
                named_turn_id: None,
                cumulative,
                declared_per_turn: None,
            });
        let message_usage = self.message_usage();
        let subagent_lifecycle = self.read_helper_lifecycle(&frame_kind);
        let helper_task_runs = self.read_helper_task_runs(&frame_kind);
        let results: Vec<_> = (frame_kind == "user")
            .then(|| self.message.as_ref()?.content.as_ref())
            .flatten()
            .into_iter()
            .flat_map(|content| &content.0)
            .filter(|block| block.block_type.as_deref() == Some("tool_result"))
            .collect();
        // A frame's structured result belongs to a single call. Launch is not completion.
        let completed_helper_id = match (results.as_slice(), &self.tool_use_result) {
            ([block], Some(output))
                if block.is_error != Some(true)
                    && output.status.as_deref() == Some("completed") =>
            {
                filter_non_empty(output.agent_id.clone())
            }
            _ => None,
        };
        let helper_counts = match frame_kind.as_str() {
            "system/task_progress" | "system/task_notification" if helper_task_runs.is_some() => {
                self.usage
                    .as_ref()
                    .and_then(|usage| helper_counts(usage.total_tokens, usage.tool_uses))
            }
            "user" if completed_helper_id.is_some() => self
                .tool_use_result
                .as_ref()
                .and_then(|result| helper_counts(result.total_tokens, result.tool_uses)),
            _ => None,
        };
        let answered_call_ids = results
            .into_iter()
            .filter_map(|block| filter_non_empty(block.tool_use_id.clone()))
            .collect();
        let message_call_ids = self
            .tool_uses(&frame_kind)
            .filter(|(_, name)| *name == CLAUDE_MESSAGE_TOOL_NAME)
            .map(|(id, _)| id.to_owned())
            .collect();
        let mcp_tool_calls =
            mcp_tool_calls(self.tool_uses(&frame_kind), self.tool_use_meta.as_ref());
        let backgrounded_helper_id = (frame_kind == "system/task_updated"
            && self.may_name_helper()
            && self.patch.as_ref().and_then(|patch| patch.is_backgrounded) == Some(true))
        .then(|| filter_non_empty(self.task_id.clone()))
        .flatten();
        let handshake = (frame_kind == "system/init").then(|| self.read_handshake());
        let invalid_mcp_servers = match (handshake.is_some(), self.mcp_server_errors.as_ref()) {
            (true, Some(Value::Object(errors))) => errors.keys().cloned().collect(),
            (true, Some(Value::Array(errors))) => errors
                .iter()
                .filter_map(|entry| entry.get("name")?.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        };
        let compaction_boundary = (frame_kind == "system/compact_boundary")
            .then_some(self.compact_metadata)
            .flatten()
            .map(|metadata| ClaudeCompactionBoundaryObservation {
                pre_tokens: read_count(metadata.pre_tokens.as_deref()),
                post_tokens: read_count(metadata.post_tokens.as_deref()),
            });
        let model_costs = is_claude_result_frame_kind(&frame_kind)
            .then_some(self.model_usage_since_last_result)
            .flatten()
            .map(|usage| {
                let identities: HashMap<_, _> = self
                    .model_usage
                    .into_iter()
                    .flat_map(|usage| usage.0)
                    .filter_map(|(model, entry)| Some((model, entry.canonical_model?)))
                    .collect();
                usage
                    .0
                    .into_iter()
                    .filter_map(|(model, entry)| {
                        read_model_cost(&model, entry, identities.get(&model).map(String::as_str))
                    })
                    .collect()
            });
        let result_input_uuid = is_claude_result_frame_kind(&frame_kind)
            .then(|| Uuid::parse_str(self.user_message_uuid.as_deref()?).ok())
            .flatten();
        let command = if frame_kind == "command_lifecycle" {
            read_command_lifecycle(self.command_uuid, self.state.as_deref())
        } else {
            None
        };
        ClaudeInboundFrameObservation {
            command,
            unresolved_parent: self.agent_id.is_none() && self.parent_tool_use_id.is_some(),
            subagent_id: self.agent_id.or(self.parent_tool_use_id),
            frame_kind,
            cumulative_usage,
            message_usage,
            subagent_lifecycle,
            helper_task_runs,
            backgrounded_helper_id,
            answered_call_ids,
            completed_helper_id,
            helper_counts,
            message_call_ids,
            mcp_tool_calls,
            invalid_mcp_servers,
            handshake,
            compaction_boundary,
            model_costs,
            result_input_uuid,
        }
    }

    fn tool_uses(&self, frame_kind: &str) -> impl Iterator<Item = (&str, &str)> {
        (frame_kind == "assistant")
            .then(|| self.message.as_ref()?.content.as_ref())
            .flatten()
            .into_iter()
            .flat_map(|content| &content.0)
            .filter(|block| block.block_type.as_deref() == Some("tool_use"))
            .filter_map(|block| Some((block.id.as_deref()?, block.name.as_deref()?)))
            .filter(|(id, _)| !id.is_empty())
    }

    fn read_handshake(&self) -> ClaudeHandshakeDeclaration {
        ClaudeHandshakeDeclaration {
            sandbox_enabled: self.sandbox_enabled,
            fast_mode: ClaudeFastModeDeclaration {
                fast_mode_state: filter_non_empty(self.fast_mode_state.clone()),
                fast_mode_disabled_reason: filter_non_empty(self.fast_mode_disabled_reason.clone()),
            },
            capabilities: self
                .capabilities
                .as_ref()
                .map_or_default(|list| list.0.clone()),
            mcp_servers: self
                .mcp_servers
                .as_ref()
                .map(normalize_claude_mcp_server_init_census),
            memory_stores: self
                .memory_paths
                .iter()
                .flat_map(|paths| [paths.auto.clone(), paths.team.clone()])
                .flatten()
                .filter_map(|path| FilesystemPath::new(path).ok())
                .collect(),
        }
    }

    fn may_name_helper(&self) -> bool {
        filter_non_empty(self.task_type.as_deref())
            .is_none_or(|kind| kind == CLAUDE_HELPER_TASK_TYPE)
    }

    fn read_helper_task_runs(&self, frame_kind: &str) -> Option<ClaudeHelperTaskRuns> {
        match frame_kind {
            "system/background_tasks_changed" => Some(ClaudeHelperTaskRuns::Listed(
                ClaudeListedTask::helper_runs(&self.tasks.as_ref()?.0)?,
            )),
            "system/task_started"
            | "system/task_updated"
            | "system/task_progress"
            | "system/task_notification"
                if self.may_name_helper() =>
            {
                let status = (frame_kind == "system/task_updated")
                    .then(|| self.patch.as_ref()?.status.as_deref())
                    .flatten();
                let terminal = match status {
                    Some("completed") => Some(ClaudeHelperOutcome::Completed),
                    Some("failed") => Some(ClaudeHelperOutcome::Failed),
                    Some("killed") => Some(ClaudeHelperOutcome::Stopped),
                    _ => None,
                };
                Some(ClaudeHelperTaskRuns::Event {
                    task_id: filter_non_empty(self.task_id.clone())?,
                    call_id: self.tool_use_id.clone(),
                    run_id: filter_non_empty(self.run_id.clone()),
                    terminal,
                    clears_terminal: matches!(status, Some("pending" | "running" | "paused")),
                })
            }
            _ => None,
        }
    }

    // A helper's start from its `task_started`, and its end from the `task_notification` of the
    // task the frame names; a background command's task reads as no helper.
    fn read_helper_lifecycle(&mut self, frame_kind: &str) -> Option<ClaudeSubagentLifecycleSignal> {
        let subagent_id = filter_non_empty(self.task_id.clone())?;
        if !self.may_name_helper() {
            return None;
        }
        let signal = match frame_kind {
            "system/task_started" => ClaudeSubagentSignal::SubagentStart,
            "system/task_notification" => {
                ClaudeHelperOutcome::notification(self.status.as_deref()?)?;
                ClaudeSubagentSignal::SubagentStop
            }
            _ => return None,
        };
        let words = |text: Option<String>| {
            text.filter(|_| signal == ClaudeSubagentSignal::SubagentStart)
                .and_then(|s| MessageContent::new(s).ok())
        };
        Some(ClaudeSubagentLifecycleSignal {
            signal,
            task: words(self.description.take()),
            prompt: words(self.prompt.take()),
            is_declared_helper: self.task_type.as_deref() == Some(CLAUDE_HELPER_TASK_TYPE),
            prior_outcome: None,
            backgrounded: None,
            subagent_id,
            parent_tool_use_id: filter_non_empty(self.tool_use_id.clone()),
            parent_task_id: filter_non_empty(self.parent_task_id.clone()),
            subagent_type: (signal == ClaudeSubagentSignal::SubagentStart)
                .then(|| filter_non_empty(self.subagent_type.clone()))
                .flatten(),
            is_backgrounded: self.is_backgrounded,
        })
    }
}

/// Join the provider's MCP names to their own calls. Ambiguous metadata names no tool.
pub(super) fn mcp_tool_calls<'a>(
    calls: impl Iterator<Item = (&'a str, &'a str)>,
    metadata: Option<&LenientList<ClaudeToolUseMetadata>>,
) -> ClaudeMcpToolCalls {
    let mut names = HashMap::new();
    for entry in metadata.into_iter().flat_map(|entries| &entries.0) {
        if let Some(id) = entry.id.as_deref() {
            names
                .entry(id)
                .and_modify(|name| *name = None)
                .or_insert(entry.tool_name.as_ref());
        }
    }
    let mut joined = ClaudeMcpToolCalls::new();
    for (id, name) in calls {
        if name.starts_with(TOOL_SERVER_TOOL_PREFIX) {
            joined
                .entry(id.to_owned())
                .and_modify(|name| *name = None)
                .or_insert_with(|| {
                    Some(ClaudeMcpTool {
                        name: names.get(id).copied().flatten()?.clone(),
                        delivered: FreeFormText::new(name.to_owned()).ok()?,
                    })
                });
        }
    }
    joined
}

// A snapshot needs both native counters. Neither an absent nor an invalid count means zero.
fn helper_counts(tokens: Option<u64>, tools: Option<u64>) -> Option<ClaudeHelperCounts> {
    Some(ClaudeHelperCounts {
        tokens: SafeInt::new(tokens?)?,
        tools: SafeInt::new(tools?)?,
    })
}

// The counts a message's or a turn's `usage` carries; `None` where it carries none.
fn read_token_counts(usage: &ClaudeTokenUsage) -> Option<UsageAxisCounts> {
    let counts = UsageAxisCounts {
        input: read_count(usage.input_tokens.as_deref()),
        cached_input: read_count(usage.cache_read_input_tokens.as_deref()),
        cache_write_input: read_count(usage.cache_creation_input_tokens.as_deref()),
        output: read_count(usage.output_tokens.as_deref()),
        reasoning_output: None,
        total: None,
    };
    (counts != UsageAxisCounts::default()).then_some(counts)
}

// What prices a message's request: its exact model and speed,
// its region where it names one other than `global` or `not_available`, and its longer-lifetime
// cache write and web searches so far. A text that does not fit its type reads as absent.
fn read_request_facts(model: Option<&str>, usage: &ClaudeTokenUsage) -> ClaudeMessageRequestFacts {
    ClaudeMessageRequestFacts {
        model_id: model.and_then(|model| FreeFormText::new(model.to_owned()).ok()),
        speed: usage.speed.clone().and_then(BoundedText::new),
        processing_region: usage
            .inference_geo
            .clone()
            .filter(|region| !CLAUDE_NO_REGION_WORDS.contains(&region.as_str()))
            .and_then(BoundedText::new),
        cache_write_extended_tokens: usage.cache_creation.as_ref().and_then(|cache_creation| {
            read_count(cache_creation.ephemeral_1h_input_tokens.as_deref())
        }),
        web_search_requests: usage
            .server_tool_use
            .as_ref()
            .and_then(|server_tool_use| read_count(server_tool_use.web_search_requests.as_deref())),
    }
}

// Use the exact model key to match streamed usage, even when two keys share one price.
fn read_model_cost(
    model: &str,
    entry: ClaudeModelUsageEntry,
    canonical: Option<&str>,
) -> Option<ClaudeModelCost> {
    let pricing_model_id = entry
        .canonical_model
        .as_deref()
        .into_iter()
        .chain(canonical)
        .filter(|id| !id.trim().is_empty())
        .find_map(|id| FreeFormText::new(id.to_owned()).ok());
    Some(ClaudeModelCost {
        model_id: FreeFormText::new(model.to_owned()).ok()?,
        pricing_model_id,
        counts: UsageAxisCounts {
            input: read_count(entry.input_tokens.as_deref()),
            cached_input: read_count(entry.cache_read_input_tokens.as_deref()),
            cache_write_input: read_count(entry.cache_creation_input_tokens.as_deref()),
            output: read_count(entry.output_tokens.as_deref()),
            reasoning_output: None,
            total: None,
        },
        web_search_requests: read_count(entry.web_search_requests.as_deref()),
        cost_usd: entry.cost_usd,
        cost_basis: entry.cost_basis,
    })
}

// One member's count; a member that is no whole count reads as absent.
fn read_count(member: Option<&RawValue>) -> Option<u64> {
    member.and_then(|member| serde_json::from_str::<u64>(member.get()).ok())
}

// Only an actual empty list clears a declaration. A malformed row cannot erase
// other names, and an entirely unreadable list is not a replacement.
fn read_command_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    let Some(LenientList(rows)) =
        read_lenient::<_, LenientList<LenientElement<String>>>(deserializer)?
    else {
        return Ok(None);
    };
    let empty = rows.is_empty();
    let names: Vec<_> = rows
        .into_iter()
        .filter_map(|entry| filter_non_empty(entry.0))
        .collect();
    Ok((empty || !names.is_empty()).then_some(names))
}
