//! The payload of a provider's own subagent starting and finishing under a run.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::envelope::{
    SourceEpoch, SourcePosition, check_epoch_stamp, epoch_stamp_dependent_required,
};
use crate::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use crate::provider::id::ProviderId;
use crate::provider::tool_call::ToolCallId;
use crate::run::id::RunId;
use crate::run::queue::MessageContent;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;
use crate::wire::text::branded_free_form_text;

branded_free_form_text! {
    /// A provider's own id of one helper, unique within its provider's run.
    pub struct SubagentId(PROVIDER_WIRE_HANDLE_MAX_LEN);
}

/// The `agent.subagent.started`, `agent.subagent.completed`, `agent.subagent.stopped`,
/// `agent.subagent.backgrounded` and `agent.subagent.foregrounded` payload: a helper the provider
/// started under the run `run_id`, by the provider's own id, and the tool call it was opened under
/// where the provider names one, and the helper's own run where one was started. `subagent_id` is
/// unique only within its provider's run, so a completion pairs to its start on `run_id`,
/// `provider` and `subagent_id` together. A stop of a helper already interrupted, and a helper's
/// move to the background and back, carry the run the helper runs under in `run_id` and the
/// helper's own run in `child_run_id`. It takes the epoch stamp: `source_epoch` and
/// `source_position` come together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct SubagentLifecyclePayload {
    /// The session.
    pub session_id: SessionId,
    /// The run the helper runs under.
    pub run_id: RunId,
    /// The provider.
    pub provider: ProviderId,
    /// The provider's own id for the helper.
    pub subagent_id: SubagentId,
    /// The helper's own run, which its usage is counted toward, where the daemon started one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub child_run_id: Option<RunId>,
    /// The tool call the helper was opened under, where the provider names one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ToolCallId")]
    pub parent_tool_call_id: Option<ToolCallId>,
    /// True only on a verified launch. A later message can start another run of the same helper.
    #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
    pub is_launch: bool,
    /// The provider's short task description, separate from the full opening message.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "MessageContent")]
    pub task: Option<MessageContent>,
    /// The execution epoch a late row is attributed to; comes with `source_position`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourceEpoch")]
    #[garde(custom(|epoch: &Option<SourceEpoch>, (): &()| {
        check_epoch_stamp(*epoch, self.source_position, true)
    }))]
    pub source_epoch: Option<SourceEpoch>,
    /// The run position the row occupies within its epoch; comes with `source_epoch`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourcePosition")]
    pub source_position: Option<SourcePosition>,
}

/// A provider's cumulative progress for a helper. The carrier owns the event and its stamp.
/// These counters are for display only and never enter the usage or pricing ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = epoch_stamp_dependent_required()))]
pub struct SubagentProgressPayload {
    /// The session.
    pub session_id: SessionId,
    /// The run carrying the helper.
    pub run_id: RunId,
    /// The helper's own run.
    pub child_run_id: RunId,
    /// The provider.
    pub provider: ProviderId,
    /// The provider's id for the helper.
    pub subagent_id: SubagentId,
    /// Total tokens reported for this invocation.
    pub tokens: SafeInt<0>,
    /// Total tools used in this invocation.
    pub tool_count: SafeInt<0>,
    /// The execution epoch a late row is attributed to; comes with `source_position`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourceEpoch")]
    #[garde(custom(|epoch: &Option<SourceEpoch>, (): &()| {
        check_epoch_stamp(*epoch, self.source_position, true)
    }))]
    pub source_epoch: Option<SourceEpoch>,
    /// The run position the row occupies within its epoch; comes with `source_epoch`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SourcePosition")]
    pub source_position: Option<SourcePosition>,
}

/// The TypeScript module of a provider's own subagent's lifecycle.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "run/subagent",
    doc: "The payload of a provider's own subagent starting and finishing under a run.",
    definitions: &[
        Definition::read::<SubagentId>(),
        Definition::read::<SubagentLifecyclePayload>(),
        Definition::read::<SubagentProgressPayload>(),
    ],
    constants: &[],
    method_tables: &[],
};
