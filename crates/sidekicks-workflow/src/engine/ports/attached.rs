//! What one agent step may call through its tool edges.

use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

use super::tool_call::AttachedReceipt;
use super::{AgentStepRequest, PortError};
use crate::agent_tools::expired;
use crate::runs::step_action::StepActionVerdict;
use crate::secrets::redaction::RunRedaction;

/// One admission shared by the parts of a single attached Code or MCP action.
/// The first effect resolves it. Step failures can be converted to output items,
/// so the caller also needs the original refusal outside the step result.
pub struct AttachedCall {
    /// The authenticated agent run, including for a nested call.
    pub(crate) run: RunId,
    /// Only a native id can address the same action on reconnect.
    pub(crate) receipt: Option<AttachedReceipt>,
    /// A retained operation may only resume, never repeat an uncertain effect.
    pub(crate) recovering: bool,
    before: AppendCancellation,
    admitted: OnceLock<bool>,
}

impl AttachedCall {
    /// Retain the original workflow callback for this one step.
    pub fn new(
        before: AppendCancellation,
        run: RunId,
        receipt: Option<AttachedReceipt>,
        recovering: bool,
    ) -> Self {
        Self {
            run,
            receipt,
            recovering,
            before,
            admitted: OnceLock::new(),
        }
    }

    /// Refuse preparation if the caller lost authority before this action started.
    pub fn check(&self) -> Result<(), DomainError> {
        if self.admitted.get().is_none() && self.before.is_canceled() {
            self.admitted.get_or_init(|| false);
        }
        if self.admitted.get() == Some(&false) {
            return Err(expired());
        }
        Ok(())
    }

    /// Refuse an expired caller at first dispatch. Once accepted, the workflow owns the action.
    pub fn admit(&self) -> Result<(), DomainError> {
        self.admitted.get_or_init(|| !self.before.is_canceled());
        self.check()
    }

    /// Stop an outstanding read or gate wait on withdrawal. Never wrap dispatch.
    pub async fn prepare<F: Future>(
        caller: Option<&Self>,
        work: F,
    ) -> Result<F::Output, DomainError> {
        let Some(caller) = caller else {
            return Ok(work.await);
        };
        caller.before.prepare(work).await.ok_or_else(|| {
            caller.admitted.get_or_init(|| false);
            expired()
        })
    }

    /// Withdraw a pending step card through its original owner and drain the answer.
    pub(crate) async fn approve(
        &self,
        mut answer: BoxFuture<'_, Result<StepActionVerdict, PortError>>,
        cancel: CancellationToken,
    ) -> Result<StepActionVerdict, PortError> {
        let mut started = false;
        let waiting = async {
            started = true;
            answer.as_mut().await
        };
        match Self::prepare(Some(self), waiting).await {
            Ok(result) => result,
            Err(refusal) => {
                if started {
                    cancel.cancel();
                    if let Err(error) = answer.await {
                        tracing::warn!(
                            error = &*error as &(dyn std::error::Error + 'static),
                            "withdrawing the workflow tool's approval failed"
                        );
                    }
                }
                Err(refusal.into())
            }
        }
    }
}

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
        call: AttachedCall,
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
