//! What a Claude Code process declares about itself, as the stream reader reads it: the
//! `initialize` reply's models, the one match of a model against them, styles, fast mode and
//! agents, the `system/init` handshake's commands, capabilities, MCP servers and memory stores, and
//! the routing facts of each inbound frame.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::event::usage::CompactionTrigger;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::McpToolName;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::driver::contract::known_names::ProviderAgent;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusIngestResult;
use sidekicks_provider::record_readers::is_digits;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use uuid::Uuid;

use crate::event_normalizer::{ClaudeHelperOutcome, ClaudeSubagentLifecycleSignal};
use crate::session::transport::control::ClaudePermissionMode;
use crate::spawn::launch::initialize_reply::ClaudeCommandRows;

/// A fast-mode declaration as sent: `fast_mode_state` and `fast_mode_disabled_reason`, as the
/// `initialize` reply and each `system/init` report them; `None` where the frame carries none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeFastModeDeclaration {
    /// The state.
    pub(crate) fast_mode_state: Option<String>,
    /// Why it is off, where it is.
    pub(crate) fast_mode_disabled_reason: Option<String>,
}

/// The `system/init` facts routed after the reader observes its commands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeHandshakeDeclaration {
    /// Whether the process runs this turn's commands in its sandbox.
    pub(crate) sandbox_enabled: Option<bool>,
    /// The fast mode it reports.
    pub(crate) fast_mode: ClaudeFastModeDeclaration,
    /// The open `capabilities` set, each token as sent, such as `interrupt_cancel_queued_v1`.
    pub(crate) capabilities: Vec<String>,
    /// The readings of the MCP servers `mcp_servers` lists, with the rows refused; `None` where
    /// the frame carries no list.
    pub(crate) mcp_servers: Option<McpServerStatusIngestResult>,
    /// The folders in `memory_paths`, auto memory first. The inspector checks each path in the
    /// process's filesystem before keeping it. Empty when auto memory is off.
    pub(crate) memory_stores: Vec<FilesystemPath>,
}

/// One model the `initialize` reply offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeOfferedModel {
    /// What Claude Code takes as `--model`: a short alias or a full id.
    pub(crate) value: String,
    /// The full model id, where the reply resolves one.
    pub(crate) resolved_model: Option<String>,
    /// The name Claude Code shows for it, where the reply gives one.
    pub(crate) display_name: Option<String>,
    /// Whether this process offers fast output on this model.
    pub(crate) supports_fast_mode: bool,
    /// The effort levels it takes; `None` for a model with no effort axis.
    pub(crate) effort_levels: Option<Vec<String>>,
}

/// What the `initialize` reply declared about the session's models, styles, commands and agents:
/// the models it offers, in its order, which of them run in auto mode, the output styles the
/// process offers, the commands it lists, and the agents it offers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeInitializeDeclaration {
    /// The permission mode Claude Code started in, where it names one we know.
    pub(crate) current_permission_mode: Option<ClaudePermissionMode>,
    /// Whether Claude Code started with its command sandbox enabled.
    pub(crate) sandbox_enabled: Option<bool>,
    /// The fast mode it reports.
    pub(crate) fast_mode: ClaudeFastModeDeclaration,
    /// The models, in its order.
    pub(crate) models: Vec<ClaudeOfferedModel>,
    /// Each name, alias and full id alike, of a model that runs in auto mode, the only ones
    /// Reviewed is offered on.
    pub(crate) auto_mode_models: HashSet<String>,
    /// The output styles.
    pub(crate) output_styles: Vec<String>,
    /// The output style the process runs with, where the reply names one.
    pub(crate) output_style: Option<String>,
    /// The commands it lists, by name without the `/`, in its order.
    pub(crate) commands: Option<ClaudeCommandRows>,
    /// The agents the process offers, in its order, each with its description.
    pub(crate) agents: Vec<ProviderAgent>,
}

/// One frame's cumulative token readings; the driver differences them, the reader never does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeCumulativeUsageObservation {
    /// The turn the metered frame names, or `None` where it names none.
    pub(crate) named_turn_id: Option<String>,
    /// The cumulative counts.
    pub(crate) cumulative: UsageAxisCounts,
    /// The wire's own per-turn figure where one exists; a cross-check only.
    pub(crate) declared_per_turn: Option<UsageAxisCounts>,
}

/// A compaction boundary, the only evidence that a compaction applied, with the counts its
/// `compact_metadata` states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeCompactionBoundaryObservation {
    /// Whether Claude applied an automatic or a requested reduction.
    pub(crate) trigger: Option<CompactionTrigger>,
    /// Claude's own elapsed time.
    pub(crate) duration_ms: Option<u64>,
    /// The tokens the context held before the compaction.
    pub(crate) pre_tokens: Option<u64>,
    /// The tokens it holds after.
    pub(crate) post_tokens: Option<u64>,
}

/// One assistant message's usage: its id and its counts so far, which a later reading of the
/// same message raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeMessageUsageObservation {
    /// The message's id.
    pub(crate) message_id: String,
    /// Its counts so far.
    pub(crate) counts: UsageAxisCounts,
    /// What prices its request, as this reading carries it.
    pub(crate) request: ClaudeMessageRequestFacts,
}

/// What prices one assistant message's request, each absent where the message carries none or a
/// value that does not fit: its exact model, its speed as given, its
/// region (none for `global` or `not_available`), and its longer-lifetime cache write and web
/// searches so far.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeMessageRequestFacts {
    /// The model.
    pub(crate) model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The speed tier.
    pub(crate) speed: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The region it was processed in.
    pub(crate) processing_region: Option<BoundedText<1, EVENT_FIELD_MAX_LEN>>,
    /// The cache write at the longer lifetime so far.
    pub(crate) cache_write_extended_tokens: Option<u64>,
    /// The web searches so far.
    pub(crate) web_search_requests: Option<u64>,
}

/// One model's usage and cost since the process's previous result, its first since the process
/// started, as a `result`'s `model_usage_since_last_result` entry states them over every thread.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeModelCost {
    /// The model as reported, including any larger-window mark.
    pub(crate) model_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The provider's exact price lookup name, when it supplied one.
    pub(crate) pricing_model_id: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The input, cached input, cache write and output, each absent where it is no whole count.
    pub(crate) counts: UsageAxisCounts,
    /// `webSearchRequests`, absent where it is no whole count.
    pub(crate) web_search_requests: Option<u64>,
    /// `costUSD`, the spend on the model in dollars, where it is a number.
    pub(crate) cost_usd: Option<f64>,
    /// `costBasis`, absent for list pricing and unknown for a malformed value.
    pub(crate) cost_basis: Option<String>,
}

/// A confirmed MCP identity keeps both names because a delivered name can be normalized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeMcpTool {
    /// The name on the provider's request.
    pub(crate) delivered: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// The original name on the server.
    pub(crate) name: McpToolName,
}

/// Every MCP call by its wire id, including calls whose identity is missing or ambiguous.
pub(crate) type ClaudeMcpToolCalls = HashMap<String, Option<ClaudeMcpTool>>;

/// Native totals for a helper's progress display. These are never usage deltas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeHelperCounts {
    /// All tokens the provider reports for this task.
    pub(crate) tokens: SafeInt<0>,
    /// Tool uses the provider reports for the same task.
    pub(crate) tools: SafeInt<0>,
}

/// Native task observations that can identify a helper or its current run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeHelperTaskRuns {
    /// A single task event belongs to exactly one run.
    Event {
        /// The stable native task id.
        task_id: String,
        /// The call named on this event, absent on some native updates.
        call_id: Option<String>,
        /// The run of that task, where numbered.
        run_id: Option<String>,
        /// A terminal status observed in a task update.
        terminal: Option<ClaudeHelperOutcome>,
        /// A running or paused status supersedes a prior terminal patch.
        clears_terminal: bool,
    },
    /// A list can carry updates for several helpers alongside unrelated tasks.
    Listed(HashMap<String, Option<String>>),
}

/// How Claude Code dropped a message it was sent without starting it: `discarded` for one still
/// queued as the session ends, `refused` on the same drop path's other arm and for a peer message
/// the receiver's policy declined, and `cancelled` for one an interrupt sent with `cancel_queued`
/// took back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeCommandDrop {
    /// Still queued as the session ended.
    Discarded,
    /// Refused, by the drop path or the receiver's policy.
    Refused,
    /// Taken back by an interrupt.
    Cancelled,
}

/// What happened to a submitted message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeCommandState {
    /// Claude Code started the command.
    Started,
    /// Claude Code completed the command after its turn's result.
    Completed,
    /// Claude Code dropped the message.
    Dropped(ClaudeCommandDrop),
}

/// A recognized command transition with the original provider message id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeCommandLifecycle {
    /// The exact, nonempty uuid as sent.
    pub(crate) command_uuid: String,
    /// The provider's transition.
    pub(crate) state: ClaudeCommandState,
}

/// Native frames alone carry live effects. Only the first copy emits content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeFrameSource {
    /// A normal incoming frame.
    Native,
    /// The first live copy of a previously mirrored message.
    NativeReplay,
    /// A historical row not yet seen on the live channel.
    Mirror,
    /// A subsequent reading can improve usage without reapplying any other effect.
    UsageOnly,
}

impl ClaudeFrameSource {
    /// Should this frame apply the live call and control observations?
    pub(crate) fn is_native(self) -> bool {
        matches!(self, Self::Native | Self::NativeReplay)
    }

    /// Should this frame produce transcript rows?
    pub(crate) fn has_content(self) -> bool {
        matches!(self, Self::Native | Self::Mirror)
    }
}

/// The routing facts of one inbound stream frame, not the frame itself.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeInboundFrameObservation {
    /// The `type/subtype` wire kind, as sent and untrusted.
    pub(crate) frame_kind: String,
    /// Conversation explicitly named by a native frame, when present.
    pub(crate) provider_session_id: Option<String>,
    /// Which observations this copy may contribute.
    pub(crate) source: ClaudeFrameSource,
    /// The native block UUID when the frame carries one.
    pub(crate) uuid: Option<Uuid>,
    /// The model response identity shared by all its blocks, even before usage arrives.
    pub(crate) request_id: Option<blake3::Hash>,
    /// Shared by turn admission, controls, goals, compaction and message receipts.
    pub(crate) command: Option<ClaudeCommandLifecycle>,
    /// The helper's id, or the parent call while waiting to resolve a parent-only frame.
    pub(crate) subagent_id: Option<String>,
    /// The frame supplied only a parent call and no helper registration has identified it yet.
    pub(crate) unresolved_parent: bool,
    /// The frame's usage reading.
    pub(crate) cumulative_usage: Option<ClaudeCumulativeUsageObservation>,
    /// An assistant message's usage.
    pub(crate) message_usage: Option<ClaudeMessageUsageObservation>,
    /// The helper lifecycle signal it carries.
    pub(crate) subagent_lifecycle: Option<ClaudeSubagentLifecycleSignal>,
    /// Absent run ids leave attribution by task id alone.
    pub(crate) helper_task_runs: Option<ClaudeHelperTaskRuns>,
    /// The helper a `task_updated` frame moves to the background.
    pub(crate) backgrounded_helper_id: Option<String>,
    /// The tool calls a `user` frame's tool results answer.
    pub(crate) answered_call_ids: Vec<String>,
    /// The helper named by a single successful Agent result reporting completion.
    pub(crate) completed_helper_id: Option<String>,
    /// A task event's or a completed Agent result's two cumulative counters.
    pub(crate) helper_counts: Option<ClaudeHelperCounts>,
    /// The `SendMessage` calls an `assistant` frame makes.
    pub(crate) message_call_ids: Vec<String>,
    /// The calls of MCP servers an `assistant` frame makes.
    pub(crate) mcp_tool_calls: ClaudeMcpToolCalls,
    /// Declarations skipped by validation, never evidence of an account policy exclusion.
    pub(crate) invalid_mcp_servers: Vec<String>,

    /// The `system/init` declaration, which rides the observation so routing always sees it.
    pub(crate) handshake: Option<ClaudeHandshakeDeclaration>,
    /// The compaction boundary it carries.
    pub(crate) compaction_boundary: Option<ClaudeCompactionBoundaryObservation>,
    /// A `result`'s spend per model since the process's previous result; `None` on a `result`
    /// carrying no figures and on any other frame, while an empty list states nothing spent.
    pub(crate) model_costs: Option<Vec<ClaudeModelCost>>,
    /// The message a `result` names as the input of the turn it ends, by its `user_message_uuid`;
    /// `None` where it names none or no uuid, and on any other frame.
    pub(crate) result_input_uuid: Option<Uuid>,
}
impl ClaudeInitializeDeclaration {
    /// The offered model `model` names: compared lowercase, with a window suffix such as `-1m`
    /// read as `[1m]` and never dropped, first against each `value`, then against each full id.
    pub(crate) fn offered_model(&self, model: &str) -> Option<&ClaudeOfferedModel> {
        let model = canonical_model_id(model);
        self.models
            .iter()
            .find(|offered| canonical_model_id(&offered.value) == model)
            .or_else(|| {
                self.models.iter().find(|offered| {
                    offered
                        .resolved_model
                        .as_deref()
                        .is_some_and(|resolved| canonical_model_id(resolved) == model)
                })
            })
    }
}

// `model` trimmed and lowercased, a window suffix such as `-1m` spelled `[1m]` as Claude Code's
// own ids spell it.
fn canonical_model_id(model: &str) -> String {
    let model = model.trim().to_lowercase();
    let window = model
        .rsplit_once('-')
        .filter(|(_, suffix)| suffix.strip_suffix('m').is_some_and(is_digits));
    match window {
        Some((base, suffix)) => format!("{base}[{suffix}]"),
        None => model,
    }
}
