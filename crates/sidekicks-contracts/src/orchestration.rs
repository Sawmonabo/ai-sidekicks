//! The session's agent tree as a client reads it, run admission under an agent and its refusal
//! record, and their two methods, `agent.run.create` and `agent.childRunLink.list`.
//!
//! The daemon keeps one parent-to-child index per session, built from the provider stream, because
//! neither provider lists its children back on a resume. That index is the one source of the child
//! tree, every fan-out count and each agent's spend; `agent.childRunLink.list` is the only method
//! that reads it. How a child was reached stays in the index and is never sent: the screen draws
//! the tree, provider and model, never a mechanism word.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::binding::AgentBindingOverrides;
use crate::agent::definition::{AgentDefinitionId, AgentId};
use crate::agent::tree::{AgentTreeMember, ChildHandle};
use crate::event::envelope::SourceEpoch;
use crate::event::usage::{CompactionTrigger, ContextRequest};
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::method::{KeyedRequest, methods};
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::driver::methods::{
    PROVIDER_WIRE_HANDLE_MAX_LEN, PROVIDER_WIRE_REASON_MAX_LEN, PROVIDER_WIRE_TOKEN_MAX_LEN,
};
use crate::provider::id::ProviderId;
use crate::provider::tool_call::{ToolCallAction, ToolCallId};
use crate::release_manifest::Sha256Hex;
use crate::run::failure_cause::RunFailureCause;
use crate::run::id::RunId;
use crate::run::queue::MessageContent;
use crate::run::queued::RunSettingSources;
use crate::run::state::RunState;
use crate::session::cost::{
    SessionBudgetReadRequest, SessionBudgetState, SessionCostReceipt,
    SessionCostReceiptReadRequest, TokensPerRun, UsdMicros,
};
use crate::session::id::SessionId;
use crate::transcript::child_run_summary::refuse_self_parenting_run;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::id::ClientUuid;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// Why the daemon itself interrupted a run: a step or spend limit the person set was reached, the
/// run's workflow phase was canceled, the daemon restarted under the run, or the person stopped the
/// service while the run was live. The person's own interrupt has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum InterruptReason {
    /// The step limit was reached.
    StepLimit,
    /// The spend limit was reached.
    SpendLimit,
    /// The run's workflow phase was canceled.
    WorkflowPhaseCanceled,
    /// The daemon restarted under the run: a child held in a pause, a provider's helper whose
    /// lead's stop won, or a run whose turn its provider no longer held.
    DaemonRestart,
    /// The person stopped the service while the run was live.
    DaemonStop,
}

/// A run's own limits: `tokenLimit` is its `Tokens per run`, input and output together, absent
/// meaning unlimited. A request's override, and the value admission resolves and keeps on the
/// run's creation record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrchestrationRunConfig {
    /// The run's token limit.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TokensPerRun")]
    pub token_limit: Option<TokensPerRun>,
}

/// Declares one arm of a run create request with the members every arm repeats.
macro_rules! run_create_request {
    ($(#[doc = $doc:literal])+ $name:ident { $($target:tt)* }) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        #[schemars(inline)]
        pub struct $name {
            /// The session.
            pub session_id: SessionId,
            $($target)*
            /// The person's instruction that opens the run.
            pub content: MessageContent,
            /// The key that makes a repeated create one run.
            pub client_idempotency_key: ClientUuid,
            /// The run the new run is a child of.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "RunId")]
            pub parent_run_id: Option<RunId>,
            /// The run's limits, over the session's defaults.
            #[serde(
                default,
                skip_serializing_if = "Option::is_none",
                deserialize_with = "crate::wire::present"
            )]
            #[schemars(with = "OrchestrationRunConfig")]
            pub config: Option<OrchestrationRunConfig>,
        }
    };
}

run_create_request! {
    /// A run create aimed at a live agent in the session.
    LiveAgentRunCreateRequest {
        /// The agent.
        pub target_agent_id: AgentId,
    }
}

run_create_request! {
    /// A run create aimed at a saved definition the daemon resolves when it queues the run.
    DefinitionRunCreateRequest {
        /// The definition.
        pub target_definition_id: AgentDefinitionId,
        /// Only the settings the caller changed for this use of the definition.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "AgentBindingOverrides")]
        pub binding: Option<AgentBindingOverrides>,
    }
}

/// `agent.run.create`: admits a run under an agent, called by the daemon's own paths and
/// the SDK, never by a screen control. No count limits admission or depth: a refusal is the
/// provider's own or an unresolved target. It names exactly one target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(untagged)]
#[garde(allow_unvalidated)]
pub enum AgentRunCreateRequest {
    /// Aimed at a live agent.
    Agent(LiveAgentRunCreateRequest),
    /// Aimed at a saved definition.
    Definition(DefinitionRunCreateRequest),
}

impl KeyedRequest for AgentRunCreateRequest {}

/// The admitted run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentRunCreateResponse {
    /// The run.
    pub run_id: RunId,
    /// Its state.
    pub state: RunState,
    /// Its parent run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub parent_run_id: Option<RunId>,
}

/// A refusing error code, as a refusal record names it.
pub type OrchestrationRefusalReason = FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>;

/// A refusal's words.
pub type OrchestrationRefusalDetail = FreeFormText<PROVIDER_WIRE_REASON_MAX_LEN>;

/// The `agent.run.rejected` payload: a run create admission refused. It names no run, because
/// a refusal leaves none. `reason` is the refusing error code, and `detail` its words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentRunRejectedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The agent the run was aimed at.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentId")]
    pub target_agent_id: Option<AgentId>,
    /// The run it would have been a child of.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub parent_run_id: Option<RunId>,
    /// The refusing error code.
    pub reason: OrchestrationRefusalReason,
    /// Its words.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OrchestrationRefusalDetail")]
    pub detail: Option<OrchestrationRefusalDetail>,
}

/// `agent.childRunLink.list`: the session whose whole tree is read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct AgentChildRunLinkListRequest {
    /// The session.
    pub session_id: SessionId,
}

/// The most code points a child's result carries; a longer final message is cut to it.
pub const CHILD_RUN_RESULT_MAX_LEN: usize = 4096;

/// Why a child failed, as its `agent.run.failed` recorded it: the typed cause a reader words, and
/// the provider's own words, each where the failure carried one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChildRunFailureReason {
    /// The typed cause.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunFailureCause")]
    #[garde(dive)]
    pub failure_cause: Option<RunFailureCause>,
    /// The provider's own words, shown whole and never parsed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub provider_failure_detail: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// The tool call that first launched a provider helper, on the run that issued it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HelperLaunch {
    /// The original carrier.
    pub run_id: RunId,
    /// The call on that carrier.
    pub call_id: ToolCallId,
    /// The launch's epoch where its provider supplied a stamp.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourceEpoch")]
    pub source_epoch: Option<SourceEpoch>,
}

/// The latest reduction of this run's context. Its summary belongs only in the transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChildCompaction {
    /// How many reductions this run has completed.
    pub count: SafeInt<1>,
    /// What prompted the latest reduction, when reported.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "CompactionTrigger")]
    pub trigger: Option<CompactionTrigger>,
    /// The provider's elapsed milliseconds.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub duration_ms: Option<SafeInt<0>>,
    /// The observed size before the reduction.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub pre_compaction_tokens: Option<SafeInt<0>>,
    /// The observed size after the reduction.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub post_compaction_tokens: Option<SafeInt<0>>,
}

/// Point-in-time readings from the current run of this child alone.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChildContext {
    /// Whether a reduction is in progress on the live run.
    pub is_compacting: bool,
    /// Whether the provider indicated that the window was exceeded.
    pub exceeded: bool,
    /// The provider's latest context size.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub used_tokens: Option<SafeInt<0>>,
    /// Capacity, only where known for this child.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<0>")]
    pub window_tokens: Option<SafeInt<0>>,
    /// The last request's breakdown before billing.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ContextRequest")]
    pub last_request: Option<ContextRequest>,
    /// The latest completed reduction on this run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildCompaction")]
    pub latest_compaction: Option<ChildCompaction>,
}

/// What a child's row and head read: its name, a helper's nickname, the ask it was dispatched
/// with, then the model, the effort as one word, its tool calls, tokens and spend, when it started
/// and ended, what it is doing, its result and why it failed, and its ancestry from the lead down
/// to its parent. Whether it waits on an approval is its link's state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChildRunHead {
    /// The current run's own context, absent without a reading or compaction.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ChildContext")]
    pub context: Option<ChildContext>,
    /// Why this run stopped, when its final report named a trigger.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "crate::run::control::StopTrigger")]
    pub stop_trigger: Option<crate::run::control::StopTrigger>,
    /// The provider the child runs on.
    pub provider_name: ProviderId,
    /// Whether the child can take a steer, including after a resumable end.
    pub can_steer: bool,
    /// The name the row starts with: a run's agent's name, or for a provider's helper the role its
    /// provider started it in, as the provider wrote it, never its nickname; `null` where neither
    /// is stored.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>")]
    pub agent_name: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// The nickname a provider gave its helper, apart from its name; absent on a run and where the
    /// provider named none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>")]
    pub nickname: Option<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>>,
    /// The ask it was dispatched with, whole, or for a helper whose provider's start carries no
    /// ask, the task name it was spawned under, in words; `null` where its start recorded none.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<MessageContent>")]
    pub ask: Option<MessageContent>,
    /// The provider's short task description, if supplied apart from the ask.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<MessageContent>")]
    pub task: Option<MessageContent>,
    /// Where the model and effort on this run came from.
    #[serde(default)]
    pub setting_sources: RunSettingSources,
    /// The run's own model, omitted where unknown.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub model_id: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    /// The effort, as one word.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub effort: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    /// Its measured tool calls across the child's own runs.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<0>>")]
    pub tool_count: Option<SafeInt<0>>,
    /// Its measured tokens across the child's own runs.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<0>>")]
    pub tokens: Option<SafeInt<0>>,
    /// Its own spend, when priced.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<UsdMicros>")]
    pub spend_usd_micros: Option<UsdMicros>,
    /// When it was first dispatched, even after a later message starts another run.
    #[garde(dive)]
    pub started_at: WireInstant,
    /// Start of the latest run for the elapsed clock, when different from `startedAt`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    #[garde(dive)]
    pub run_started_at: Option<WireInstant>,
    /// When its latest run ended, `null` while it is live.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<WireInstant>")]
    #[garde(dive)]
    pub ended_at: Option<WireInstant>,
    /// What it is doing: the action of its newest call that recorded one, as that call's start
    /// recorded it, or as its end named it where the start named no subject; kept once it ends,
    /// `null` before its first.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<ToolCallAction>")]
    pub activity: Option<ToolCallAction>,
    /// Its final message once it ended, cut to [`CHILD_RUN_RESULT_MAX_LEN`] code points; `null`
    /// while it is live or where it sent none.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<FreeFormText<CHILD_RUN_RESULT_MAX_LEN>>")]
    pub result: Option<FreeFormText<CHILD_RUN_RESULT_MAX_LEN>>,
    /// Why it failed, `null` unless it failed.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<ChildRunFailureReason>")]
    #[garde(dive)]
    pub failure_reason: Option<ChildRunFailureReason>,
    /// The agents above it, empty for a step directly under a workflow run.
    pub ancestry: Vec<AgentTreeMember>,
}

/// One child in the tree: a run of its own under an agent, linked to exactly one parent run, or a
/// provider's own helper inside its parent's run, addressed by its handle. No run is its own
/// parent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
#[garde(custom(no_run_is_its_own_parent))]
pub enum ChildRunLink {
    /// A run of its own under an agent.
    Run {
        /// The child run.
        child_run_id: RunId,
        /// Its queue's handle.
        child_handle: ChildHandle,
        /// The child's version for run controls.
        run_version: SafeInt<0>,
        /// Its parent run; never the child itself.
        #[schemars(extend("type" = "string", "not" = { "const": { "$data": "1/childRunId" } }))]
        parent_run_id: RunId,
        /// The agent it runs under.
        agent_id: AgentId,
        /// The provider for commands now. The head describes the displayed run.
        command_provider: ProviderId,
        /// Opaque revision of the provider conversation and payer selected for commands.
        binding_revision: Sha256Hex,
        /// Its state.
        state: RunState,
        /// Its head.
        #[garde(dive)]
        head: ChildRunHead,
    },
    /// A provider's own helper inside its parent's run.
    ProviderChild {
        /// The helper's newest own run, whose transcript the pane opens.
        child_run_id: RunId,
        /// The carrying run's version for helper controls.
        run_version: SafeInt<0>,
        /// The carrying run, addressed with the handle for controls.
        #[schemars(extend("type" = "string", "not" = { "const": { "$data": "1/childRunId" } }))]
        run_id: RunId,
        /// Its handle.
        child_handle: ChildHandle,
        /// The original verified launch, even after the helper took another message.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "HelperLaunch")]
        launch: Option<HelperLaunch>,
        /// The helper it is a child of, when it is not the run's own.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ChildHandle")]
        parent_child_handle: Option<ChildHandle>,
        /// Its state.
        state: RunState,
        /// Whether its newest own run, still live, was moved to the background, where it runs on
        /// while its lead carries on without waiting for it, and its lead has not waited on it
        /// since; `false` wherever the provider has no such move.
        is_in_background: bool,
        /// Its head.
        #[garde(dive)]
        head: ChildRunHead,
    },
}

/// Refuses a run link whose child run is its own parent.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "garde passes a check's context by reference"
)]
fn no_run_is_its_own_parent(link: &ChildRunLink, (): &()) -> garde::Result {
    match link {
        ChildRunLink::Run {
            child_run_id,
            parent_run_id,
            ..
        }
        | ChildRunLink::ProviderChild {
            child_run_id,
            run_id: parent_run_id,
            ..
        } => refuse_self_parenting_run(child_run_id, parent_run_id),
    }
}

/// A child run the daemon refused to create, folded from the session's refusal events. A refusal
/// leaves no run, queue item or link, so this fold is the only record of work that was asked for
/// and denied. `reason` is the refusing error code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ChildRunRejection {
    /// The run it would have been a child of.
    pub parent_run_id: RunId,
    /// The agent it was aimed at.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AgentId")]
    pub target_agent_id: Option<AgentId>,
    /// The refusing error code.
    pub reason: OrchestrationRefusalReason,
    /// Its words.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "OrchestrationRefusalDetail")]
    pub detail: Option<OrchestrationRefusalDetail>,
    /// When it was refused.
    #[garde(dive)]
    pub occurred_at: WireInstant,
}

/// The agents badge's figures, supplied by the daemon because the screen may hold only part of
/// the list: the children running now, the children dispatched in all, and the children waiting
/// on an approval. Neither the live nor the waiting count exceeds the total.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|counts: &Self, (): &()| {
    if counts.live <= counts.total && counts.waiting <= counts.total {
        Ok(())
    } else {
        Err(garde::Error::new("neither the live nor the waiting count exceeds the total"))
    }
}))]
pub struct ChildRunCounts {
    /// The children running now.
    // `type` beside the reference keeps Ajv's strict types satisfied for `maximum`.
    #[schemars(extend("type" = "integer", "maximum" = { "$data": "1/total" }))]
    pub live: SafeInt<0>,
    /// The children dispatched in all.
    pub total: SafeInt<0>,
    /// The children waiting on an approval.
    #[schemars(extend("type" = "integer", "maximum" = { "$data": "1/total" }))]
    pub waiting: SafeInt<0>,
}

/// The working line a lead leaves frozen while its session still has running children.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InterruptedLead {
    /// The lead's current run.
    pub run_id: RunId,
    /// When its last turn began.
    pub started_at: WireInstant,
    /// When it stopped.
    pub interrupted_at: WireInstant,
    /// Output tokens the provider reported for the turn.
    pub tokens_received: SafeInt<0>,
    /// The last action the turn started, if any.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ToolCallAction")]
    pub activity: Option<ToolCallAction>,
}

/// One interrupted turn that still has live descendants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InterruptedTurnCount {
    /// The interruption or exchange message in the session's log.
    pub row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    /// Descendants still running in branches dispatched by this turn.
    pub live: SafeInt<1>,
}

/// The whole tree, its live counts, and the refused creates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentChildRunLinkListResponse {
    /// The tree.
    #[garde(dive)]
    pub children: Vec<ChildRunLink>,
    /// The list's stop targets in dispatch order, including held helpers eligible for a final stop.
    #[garde(skip)]
    pub stop_targets: Vec<RunId>,
    /// The badge's figures.
    #[garde(dive)]
    pub counts: ChildRunCounts,
    /// Only interruptions whose live count is nonzero, in log order.
    #[garde(skip)]
    pub interrupted_turns: Vec<InterruptedTurnCount>,
    /// The stopped working line, including when the opening page contains none of its events.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "InterruptedLead")]
    #[garde(skip)]
    pub interrupted_lead: Option<InterruptedLead>,
    /// The refused creates.
    #[garde(dive)]
    pub rejected_creates: Vec<ChildRunRejection>,
}

methods! {
    /// The agent tree's read and run admission. The client re-reads the tree on each child
    /// started or completed, run queued, create refused and run state change.
    pub const ORCHESTRATION_METHOD_DESCRIPTORS = [
        /// Admits a run under an agent.
        AgentRunCreate = mutation "agent.run.create" {
            mutating: true,
            params: AgentRunCreateRequest,
            result: AgentRunCreateResponse,
            refusals: [
                SessionNotFound, AgentNotFound, AgentRunNotFound, AgentChildRunControlRefused,
                AgentDefinitionNotFound, AgentDefinitionUnreadable, AgentDefinitionResolutionRefused,
                AgentProviderAxisInvalid, ProviderAccountNotRegistered, ProviderUnavailable,
            ],
        },
        /// Reads the session's whole agent tree.
        AgentChildRunLinkList = query "agent.childRunLink.list" {
            mutating: false,
            params: AgentChildRunLinkListRequest,
            result: AgentChildRunLinkListResponse,
            refusals: [SessionNotFound],
        },
        /// Reads the session's limits and spend.
        SessionBudgetRead = query "session.budget.read" {
            mutating: false,
            params: SessionBudgetReadRequest,
            result: SessionBudgetState,
            refusals: [SessionNotFound],
        },
        /// Reads the session's cost receipt.
        SessionCostReceiptRead = query "session.costReceipt.read" {
            mutating: false,
            params: SessionCostReceiptReadRequest,
            result: SessionCostReceipt,
            refusals: [SessionNotFound],
        },
    ];
}

/// The TypeScript module of the agent tree's reads and run admission.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "orchestration",
    doc: "The session's agent tree as a client reads it, run admission under an agent and its \
          refusal record, and their two methods, `agent.run.create` and \
          `agent.childRunLink.list`.",
    definitions: &[
        Definition::read::<InterruptReason>(),
        Definition::read::<OrchestrationRunConfig>(),
        Definition::read::<AgentRunCreateRequest>(),
        Definition::read::<AgentRunCreateResponse>(),
        Definition::read::<AgentRunRejectedPayload>(),
        Definition::read::<AgentChildRunLinkListRequest>(),
        Definition::read::<ChildRunFailureReason>(),
        Definition::read::<HelperLaunch>(),
        Definition::read::<ChildCompaction>(),
        Definition::read::<ChildContext>(),
        Definition::read::<ChildRunHead>(),
        Definition::read::<ChildRunLink>(),
        Definition::read::<ChildRunRejection>(),
        Definition::read::<ChildRunCounts>(),
        Definition::read::<InterruptedLead>(),
        Definition::read::<InterruptedTurnCount>(),
        Definition::read::<AgentChildRunLinkListResponse>(),
    ],
    constants: &[],
    method_tables: &[&ORCHESTRATION_METHOD_DESCRIPTORS],
};
