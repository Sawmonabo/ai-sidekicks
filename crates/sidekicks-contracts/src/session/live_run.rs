//! A live run at the point a client opens its session.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::agent::definition::AgentId;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::provider::account::record::ProviderAccountId;
use crate::run::id::RunId;
use crate::run::state::RunState;
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// One run of the session not yet ended, as the daemon's run record holds it now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionLiveRun {
    /// The run.
    pub run_id: RunId,
    /// The run that started it; absent on a lead run.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "RunId")]
    pub parent_run_id: Option<RunId>,
    /// Its state now.
    pub state: RunState,
    /// Its record's version.
    pub run_version: SafeInt<0>,
    /// The agent the run was created for, as its `agent.run.queued` names it.
    pub agent_id: AgentId,
    /// Who the run's first event naming anyone names, as sent; absent while none has.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<EVENT_FIELD_MAX_LEN>")]
    pub actor: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
    /// The account the run was admitted under, as its creation named it.
    pub admitted_provider_account_id: ProviderAccountId,
    /// When the run's newest `runLifecycle` event occurred.
    #[garde(dive)]
    pub touched_at: WireInstant,
    /// When this run's current turn began, absent before the first turn.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    pub turn_started_at: Option<WireInstant>,
    /// When a pause froze the working line, even if later usage or tool events arrived.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "WireInstant")]
    pub paused_at: Option<WireInstant>,
}
