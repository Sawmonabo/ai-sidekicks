//! A callback tool's call as the daemon's `sidekicks` tool route hands it to the callback-tool
//! host, and the host's answer the route returns to the provider, so no call the provider makes
//! goes unanswered.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared, select};
use serde_json::{Map, Value};
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::canonical_json::{CanonicalizationRefusal, digest_canonical_json};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_workspace::working_folder::SessionWorkingFolder;
use tokio_util::sync::CancellationToken;

use crate::account::registry::RegisteredAccount;
use crate::driver::native_helpers::PackAgent;
use crate::run::posture::PendingToolAccess;

mod delegation;
pub use delegation::{BridgeGrant, BridgeScope};

/// A spawn keeps every offered name for classifying portable rules, even when
/// an agent or workflow limits which descriptors can reach the dispatcher.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionCallbacks {
    offered: Arc<HashSet<String>>,
    allowed: Vec<SessionCallbackTool>,
}

impl SessionCallbacks {
    /// Capture the provider-specific offer before applying any narrower grants.
    pub fn new(tools: Vec<SessionCallbackTool>) -> Self {
        Self {
            offered: Arc::new(tools.iter().map(|tool| tool.name.clone()).collect()),
            allowed: tools,
        }
    }

    /// An attached workflow tool reserves its name even if a native rule excludes it.
    pub fn attach(&mut self, tool: SessionCallbackTool) {
        Arc::make_mut(&mut self.offered).insert(tool.name.clone());
        self.allowed.push(tool);
    }

    /// Task controls apply to owned handles, independently of the saved tool list.
    pub fn restrict(&mut self, permits: impl Fn(&str) -> bool) {
        self.allowed
            .retain(|tool| super::agent_run::is_task_control(&tool.name) || permits(&tool.name));
    }

    /// Names for disambiguation only. A name here does not permit a call.
    pub fn offered_names(&self) -> &Arc<HashSet<String>> {
        &self.offered
    }

    /// Whether this callback can still be registered after admission.
    pub fn permits(&self, name: &str) -> bool {
        self.allowed.iter().any(|tool| tool.name == name)
    }

    /// Only these tools may go to the host for registration.
    pub fn allowed(&self) -> &[SessionCallbackTool] {
        &self.allowed
    }
}

/// An admitted native retry can read its own receipt, never start the work again.
#[derive(Clone)]
pub enum BridgeTarget {
    /// A new task with an explicit destination.
    New(Arc<BridgeOpening>),
    /// The exact opening run previously admitted under this provider call key.
    Receipt(RunId),
}

/// One destination fixed before the permission wait. The recipient never
/// chooses the account or folder, and a retry cannot substitute new defaults.
pub struct BridgeOpening {
    /// The original destination on the admitted route.
    pub choice: BridgeChoice,
    /// The original native operation, independent of changes to General defaults.
    pub request_digest: Option<Sha256Hex>,
    /// The fully resolved independent run, before applying the caller's tool limits.
    pub resolved: AgentSubscribeEntry,
    /// An explicit account choice also fixes its credentials through the permission wait.
    pub pinned_payer: Option<RegisteredAccount>,
    /// The session's working folder and placement at selection.
    pub folder: SessionWorkingFolder,
}

/// Only an exact saved reference can spend a structured composer choice.
pub enum BridgeChoice {
    /// A binding published to the caller by its pack.
    Saved {
        /// The definition and provider binding to recheck at admission.
        agent: Box<PackAgent>,
        /// The opening that grants this start, absent when the person decides on a card.
        picked_on: Option<QueueItemId>,
    },
    /// An explicit provider with no saved role. Requires a one-use decision.
    General,
}

impl BridgeChoice {
    /// The saved binding used for both the permission and the queue receipt.
    pub fn saved(&self) -> Option<&PackAgent> {
        match self {
            BridgeChoice::Saved { agent, .. } => Some(agent),
            BridgeChoice::General => None,
        }
    }
}

/// Who handles explicit caller withdrawal after an approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallbackExecution {
    /// The host finishes the approved call.
    Complete,
    /// The host can drop the pending operation.
    Cancelable,
    /// The executor observes withdrawal through admission and settles accepted effects.
    Settle,
}

/// The original provider route and, after approval, its acting run's revocable grant.
#[derive(Clone)]
pub struct CallbackToolStanding {
    /// The level at which the provider covered this call, if known.
    pub provider_level: Option<PermissionLevel>,
    /// The live document or registration covered by the browser approval.
    pub browser_target: Option<BrowserTarget>,
    /// A new conversation's destination. Existing conversations use their own handles.
    pub bridge_target: Option<BridgeTarget>,
    /// Stable identity of a provider-authored action on this run, never a transport id.
    /// The receiving service checks the operation and arguments against its own receipt.
    pub native_request_key: Option<ClientUuid>,
    /// Only a caller with restricted tools narrows a peer's available effects.
    pub bridge_scope: Option<Arc<BridgeScope>>,
    /// Whether the calling agent can address participants on this registered route.
    pub can_message_agents: bool,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
    withdrawal: CancellationToken,
    request_lost: CancellationToken,
    service_lost: CancellationToken,
    revoked: Shared<BoxFuture<'static, ()>>,
    execution: CallbackExecution,
    /// The captured permission grant used to recheck this request before execution.
    pub(crate) access: Option<PendingToolAccess>,
}

impl CallbackToolStanding {
    /// The run or its route changed before an approved action could start.
    pub const REFUSAL: &str = "The run or its permissions changed. Request this action again.";

    /// Keep the original process, payer and calling turn as the authority for this request.
    pub fn new(
        provider_level: Option<PermissionLevel>,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            provider_level,
            browser_target: None,
            bridge_target: None,
            native_request_key: None,
            bridge_scope: None,
            can_message_agents: false,
            current: Arc::new(current),
            withdrawal: CancellationToken::new(),
            request_lost: CancellationToken::new(),
            service_lost: CancellationToken::new(),
            revoked: std::future::pending().boxed().shared(),
            execution: CallbackExecution::Complete,
            access: None,
        }
    }

    /// Keep the provider service's own disconnect distinct from the request
    /// transport. Either can close first while a call is awaiting approval.
    #[must_use]
    pub fn on_service(mut self, disconnected: CancellationToken) -> Self {
        self.service_lost = disconnected;
        self
    }

    /// A caller can withdraw an approval request. Once accepted, only tools
    /// declared cancelable can abandon their in-progress work.
    #[must_use]
    pub fn with_caller(
        mut self,
        withdrawal: CancellationToken,
        disconnected: CancellationToken,
        execution: CallbackExecution,
    ) -> Self {
        self.withdrawal = withdrawal;
        self.request_lost = disconnected;
        self.execution = execution;
        self
    }

    /// Retain one authority's loss signal alongside its synchronous admission check.
    #[must_use]
    pub fn until(mut self, revoked: impl Future<Output = ()> + Send + 'static) -> Self {
        self.revoked = select(self.revoked, revoked.boxed())
            .map(drop)
            .boxed()
            .shared();
        self
    }

    /// Hold a card under exactly the grant it was raised against.
    #[must_use]
    pub fn under(mut self, access: PendingToolAccess) -> Self {
        self.access = Some(access.clone());
        self.until(async move { access.revoked().await })
    }

    /// Once withdrawal wins, a later disconnect cannot turn this decision
    /// into a recoverable orphan. The token belongs to this call alone.
    pub fn is_withdrawn(&self) -> bool {
        self.withdrawal.is_cancelled()
    }

    fn disconnected(&self) -> bool {
        self.request_lost.is_cancelled() || self.service_lost.is_cancelled()
    }

    /// Stop admitting new effects on route loss without withdrawing an accepted call.
    pub async fn until_lost(&self) {
        if self.is_current() {
            tokio::select! {
                biased;
                () = self.withdrawal.cancelled() => {}
                () = self.request_lost.cancelled() => {}
                () = self.service_lost.cancelled() => {}
                () = self.revoked.clone() => {}
            }
        }
    }

    /// A closed transport alone leaves a durable card for restart. Explicit
    /// withdrawal and loss of the original grant cancel it instead.
    pub async fn end_of_wait(&self) -> bool {
        self.until_lost().await;
        self.finish_lost_wait()
    }

    fn finish_lost_wait(&self) -> bool {
        if !self.disconnected() {
            self.withdrawal.cancel();
        }
        self.is_withdrawn()
    }

    /// Only a host-cancelable operation can be dropped on withdrawal. An
    /// executor that handles its own admission still needs both caller signals.
    pub(crate) fn accept(&mut self) -> Option<CancellationToken> {
        match self.execution {
            CallbackExecution::Cancelable => Some(self.withdrawal.clone()),
            CallbackExecution::Settle => None,
            CallbackExecution::Complete => {
                self.withdrawal = CancellationToken::new();
                self.request_lost = CancellationToken::new();
                None
            }
        }
    }

    /// Require the original grant as well as the entry that relayed it.
    #[must_use]
    pub fn requiring(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let current = self.current;
        self.current = Arc::new(move || check() && current());
        self
    }

    /// A completed call can leave a handle for the same caller. Its own response
    /// channel need not remain open, but the original service and route must.
    pub(crate) fn same_caller(&self) -> bool {
        !self.service_lost.is_cancelled() && (self.current)()
    }

    /// Recheck without retaining the process, taking a new grant or raising another card.
    pub fn is_current(&self) -> bool {
        !self.is_withdrawn()
            && !self.request_lost.is_cancelled()
            && self.same_caller()
            && self
                .access
                .as_ref()
                .is_none_or(PendingToolAccess::is_current)
    }
}

/// Which part of a callback is about to write to the session log.
#[derive(Clone, Copy)]
pub enum CallbackWrite {
    /// A live approval answer. Loss of the grant withdraws the pending card.
    Answer,
    /// A tool effect. Loss of authority prevents only a new write.
    Action,
}

impl CallbackWrite {
    /// Keep the original caller through the store's enqueue check, including
    /// when the write never yields. Return the actual result even if the
    /// caller disappears after enqueue. Return the store's cancellation error
    /// when authority expires before enqueue. Daemon-owned work has no caller.
    pub async fn submit<T>(
        self,
        standing: Option<&CallbackToolStanding>,
        submit: impl FnOnce(Option<AppendCancellation>) -> T,
    ) -> T::Output
    where
        T: Future,
    {
        let Some(standing) = standing else {
            return submit(None).await;
        };
        let cancel = standing.withdrawal.child_token();
        let original = standing.clone();
        let guard = AppendCancellation::while_current(cancel.clone(), move || {
            if original.is_current() {
                return true;
            }
            self.lost(&original);
            false
        });
        let write = submit(Some(guard));
        tokio::pin!(write);
        tokio::select! {
            biased;
            () = standing.until_lost() => {
                self.lost(standing);
                cancel.cancel();
                write.await
            }
            result = &mut write => result,
        }
    }

    fn lost(self, standing: &CallbackToolStanding) {
        if matches!(self, Self::Answer) {
            standing.finish_lost_wait();
        }
    }
}

/// The tab and subject selected before the browser approval wait.
#[derive(Clone)]
pub struct BrowserTarget {
    /// Original tab, if the action selected one.
    pub page_id: Option<PreviewPageId>,
    /// Approval identity for that exact document or dynamic registration.
    pub identity: uuid::Uuid,
}

/// How the current conversation admitted a browser call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserToolCall {
    /// A fixed tool registered on this spawn, under the provider's page-tool policy.
    Builtin(super::agent_tools::AgentToolChanges),
    /// A tool registered live by the current page for a provider that re-lists.
    Page,
}

/// A call made by a session the person runs in a terminal. Its session id belongs to the
/// provider and its working directory belongs to the machine or distribution that accepted it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCaller {
    /// The process that owns this registration, authenticated by the local bridge.
    pub process: sidekicks_platforms::ProcessRecord,
    /// Native conversation verified on the registered process for this call.
    pub conversation: SessionId,
    /// The provider running the terminal session.
    pub provider: ProviderId,
    /// Working directory in the terminal's own path syntax.
    pub folder: PathBuf,
    /// The distribution the terminal runs in, absent for a native session.
    pub place: Option<WslPlace>,
    /// The level the provider reports for this call.
    pub level: PermissionLevel,
}

/// One callback-tool call the provider made, built by the `sidekicks` tool route from arguments it
/// has already checked against the tool's input schema. The host answers an unknown tool `failed`
/// and copies `tool_call_id` onto its answer unchanged, since a tool's start and end pair on it.
#[derive(Clone)]
pub struct CallbackToolInvocation {
    /// Hosted calls keep the route and grant that admitted them through target selection.
    pub standing: Option<CallbackToolStanding>,
    /// Present only for a caller outside the hosted session store.
    pub terminal: Option<TerminalCaller>,
    /// Present only for a tool resolved against this conversation's current browser group.
    pub browser: Option<BrowserToolCall>,
    /// The tool the provider called.
    pub tool_name: FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>,
    /// The call's arguments as the provider sent them.
    pub arguments: Map<String, Value>,
    /// The provider's id for the call.
    pub tool_call_id: ToolCallId,
    /// The session.
    pub session_id: SessionId,
    /// The run whose turn made the call.
    pub run_id: RunId,
}

impl CallbackToolInvocation {
    /// Identify the original call across lost replies. A consumed pick or
    /// subsequently changed default never changes the operation it authorized.
    /// Refuse input that cannot be written in canonical form.
    pub fn bridge_digest(
        &self,
        saved: Option<&PackAgent>,
    ) -> Result<Sha256Hex, CanonicalizationRefusal> {
        let destination =
            saved.map(|agent| (agent.definition_id, &agent.provider, &agent.updated_at));
        digest_canonical_json(&serde_json::json!([
            self.tool_name.as_str(),
            self.arguments,
            destination
        ]))
    }

    /// Only a current acting grant may supply a level to a downstream action.
    pub fn acting_level(&self) -> Option<PermissionLevel> {
        if let Some(terminal) = &self.terminal {
            return Some(terminal.level);
        }
        let standing = self.standing.as_ref().filter(|held| held.is_current())?;
        Some(standing.access.as_ref()?.level())
    }
}

/// One link between two sessions that a completed call made, for the daemon to record in the
/// call's activity row's own write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallbackToolSessionLink {
    /// The session that acted: for a copy, the new session, so a link need not start at the
    /// caller.
    pub source_session_id: SessionId,
    /// The session it acted on.
    pub target_session_id: SessionId,
    /// What it did: any kind but `related`, which only the link service adds.
    pub kind: SessionLinkKind,
}

/// The daemon's answer to a callback-tool call: only a completed call carries output and the
/// session links it made, and only a denied or failed one an error.
#[derive(Clone, Debug, PartialEq)]
pub enum CallbackToolResult {
    /// A native MCP reply, keeping screenshots and structured content intact.
    Mcp(Box<rmcp::model::CallToolResult>),
    /// The tool ran.
    Completed {
        /// What it returned.
        output: Option<Value>,
        /// The links between sessions the call made; empty when it acted on no other session.
        session_links: Vec<CallbackToolSessionLink>,
    },
    /// The approval pipeline refused the call.
    Denied {
        /// Why, for the provider.
        error: Option<String>,
    },
    /// The call could not be run or failed while running.
    Failed {
        /// Why, for the provider.
        error: Option<String>,
    },
}

impl CallbackToolResult {
    /// A call lost its original grant before reaching its selected target.
    pub fn expired() -> Self {
        Self::Denied {
            error: Some(CallbackToolStanding::REFUSAL.to_owned()),
        }
    }
}

/// The token-bound dispatcher for one spawn: the `sidekicks` tool route calls it for each
/// callback-tool call and answers the provider with what it returns.
pub type CallbackToolDispatcher =
    Arc<dyn Fn(CallbackToolInvocation) -> BoxFuture<'static, CallbackToolResult> + Send + Sync>;
