//! What one agent step may call through its tool edges.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use tokio_util::sync::CancellationToken;

use super::{AgentStepRequest, PortError};
use crate::secrets::redaction::RunRedaction;

/// A capability wired to a single workflow agent.
pub enum AttachedTool {
    /// Grant the existing session tool under its own name.
    Callback(String),
    /// Execute this pinned node only on an explicit call.
    Node {
        /// Stable for the life of this version.
        id: WorkflowNodeId,
        /// Label on the canvas.
        name: String,
        /// The agent or developer kind that runs.
        kind: String,
    },
}

/// One call's result or the request for a first-class peer run.
pub enum AttachedToolResult {
    /// A Code tool's JSON result.
    Output(Value),
    /// A native MCP reply with its media and structured content.
    Mcp(Value),
    /// The peer to run under the caller, with its own tool edges.
    Peer {
        /// The prompt includes the task the caller supplied.
        request: AgentStepRequest,
        /// Tools exclusively for the peer.
        tools: Option<Arc<dyn AgentStepTools>>,
    },
}

/// The pinned tools and expression bindings of one agent step.
pub trait AgentStepTools: Send + Sync {
    /// Lists this caller's enabled tools. A pinned callback without a name blocks the launch.
    fn list(&self) -> Result<Vec<AttachedTool>, PortError>;

    /// Whether a call to this attached node needs another place at the memory gate.
    fn needs_admission(&self, target: &WorkflowNodeId) -> bool;

    /// Runs one listed node on this step's snapshot. A call never settles a main-flow step.
    fn call(
        &self,
        level: PermissionLevel,
        target: WorkflowNodeId,
        input: Map<String, Value>,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AttachedToolResult, PortError>>;
}

/// Who asked for a run and which pinned tools that run can reach.
pub struct AgentStepScope {
    /// Measures agent processes on the server where the workflow runs.
    pub processes: Arc<dyn super::StepProcessLauncher>,
    /// Shared with every nested call, so a reply cannot expose a resolved workflow secret.
    pub redaction: Arc<RunRedaction>,
    /// Set when this agent runs as another agent's tool.
    pub caller: Option<RunId>,
    /// The edges of this agent alone.
    pub tools: Option<Arc<dyn AgentStepTools>>,
}
