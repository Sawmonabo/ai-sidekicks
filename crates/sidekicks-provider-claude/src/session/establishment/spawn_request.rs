//! What a create or a resume asks a spawn to start with, beside the legs the spawn builds from it.

use std::path::PathBuf;

use jiff::Timestamp;
use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::settings::CompactPercent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::session_control::{
    RequestedEffort, SessionToolServer, SubagentPolicy,
};

use super::resume::ClaudeContinuedTurn;

/// What a resume or create asks a spawn to start with, beside its legs.
pub(crate) struct ClaudeSpawnRequest {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The session's lead.
    pub(crate) agent_id: AgentId,
    /// The model, as Claude Code takes `--model`.
    pub(crate) model: String,
    /// The level the session runs at.
    pub(crate) execution_posture: Option<ExecutionPosture>,
    /// The callback tools the session offers.
    pub(crate) callback_tools: Option<Vec<SessionCallbackTool>>,
    /// The helpers' policy.
    pub(crate) subagent_policy: Option<SubagentPolicy>,
    /// The person's compaction bound for Claude Code; `None` leaves Claude Code's own point.
    pub(crate) auto_compact_percent: Option<CompactPercent>,
    /// The tool servers the session reaches.
    pub(crate) tool_servers: Option<Vec<SessionToolServer>>,
    /// The output schema a run's answer fills.
    pub(crate) output_schema: Option<Map<String, Value>>,
    /// Takes the tool servers' live status.
    pub(crate) on_mcp_server_status: Option<McpServerStatusProducer>,
    /// The account the process runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The Settings values the app stored for the provider.
    pub(crate) row_values: ProviderRowValues,
    /// The Ultracode value the agent asked for; `None` keeps Claude Code's own.
    pub(crate) ultracode: Option<bool>,
    /// The effort the session asked for, passed to the process; `None` asks for none.
    pub(crate) effort: Option<RequestedEffort>,
    /// Whether the effort is checked against the model's levels; a resume's is not, since Claude
    /// Code clamps a level a newer build stopped listing and reports what it applied.
    pub(crate) is_effort_checked: bool,
    /// The turn of the run in progress a resume's process continues; `None` for a create or a
    /// resume with no run in progress.
    pub(crate) continued_turn: Option<ClaudeContinuedTurn>,
    /// The home holding the resumed conversation, where it is not the account's own.
    pub(crate) conversation_home: Option<PathBuf>,
    /// When the bring-up began, read once before its spawn.
    pub(crate) began_at: Timestamp,
}
