//! One running connection to a tool server: rmcp's client over a stdio or HTTP transport, the raw
//! copy of the replies the client reads raw, which Tasks protocol the server speaks, the calls in
//! flight on it, and the handler that takes the server's own requests and notifications.
//!
//! - The lifecycle probes `server/discover` and falls back to `initialize`, so a 2026-07-28 server
//!   and a 2025-11-25 one both connect; a 2026-07-28 server declares the Tasks extension in its
//!   typed capabilities, a 2025-11-25 one `capabilities.tasks.requests.tools.call` in its raw
//!   `initialize` reply, beside `capabilities.tasks.cancel` when it takes `tasks/cancel`. The
//!   whole start is held to the server's start-up timeout.
//! - Every question the server asks goes on the questions card: one carrying a followed task's
//!   id under that task's run, any other under the run of the call in flight on the connection,
//!   and with none in flight it is answered `cancel`, since nobody saw it. While it is open, the
//!   connection's tool calls' idle window stands still.

use std::collections::HashMap;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rmcp::model::{
    ClientCapabilities, CustomNotification, ElicitRequestParams, ElicitResult, ElicitationAction,
    ErrorData, Implementation, InitializeRequestParams, ProgressNotificationParam, ProtocolVersion,
    TaskStatusNotificationParams,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, MaybeSendFuture, NotificationContext,
    RequestContext, RunningService, ServiceError, serve_client_with_lifecycle_and_ct,
};
use rmcp::{ClientHandler, RoleClient};
use serde::Deserialize as _;
use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::{McpServerName, McpToolName};
use sidekicks_contracts::provider::driver::commands::McpConnectionId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::question::QuestionClose;
use sidekicks_contracts::release_manifest::ReleaseVersion;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::mcp_server::resources::{McpServerOpening, McpToolTimeout};
use sidekicks_provider::driver::mcp_server::status::McpToolAnnotations;
use sidekicks_provider::mcp::elicitation_form::{
    compose_elicitation_result, is_supported_elicitation,
};
use sidekicks_provider::port::question::QuestionReply;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::client::calls::CallsInFlight;
use crate::client::idle_window::ToolCallActivity;
use crate::client::prompts::PromptWatchers;
use crate::client::proxy::RouteLifetime;
use crate::client::raw_copy::{DetachedRequests, RawCopyTransport, RawReplyCopy};
use crate::client::requests::{McpRequestError, PageCursors, RequestWait, ServerRequests};
use crate::client::stdio::{McpServerSandbox, StdioProcess};
use crate::client::tasks::watches::{QuestionOutcome, TaskWatches};
use crate::client::tasks::{McpServerEndpoint, McpTaskGeneration};
use crate::inventory_service::tool::WorkflowGrant;
use crate::sign_in::address_digest::ServerAddressDigest;
use crate::sign_in::authorizer::{ConnectionSignIn, SignInAuthorizationError};

mod reach;
pub(super) mod standing;

/// The notification a 2025-11-25 server sends when a task's status changes.
const V1_TASK_STATUS_METHOD: &str = "notifications/tasks/status";

/// The `_meta` key naming the task a 2025-11-25 server's request belongs to.
pub(super) const RELATED_TASK_META_KEY: &str = "io.modelcontextprotocol/related-task";

/// How long a server may take to start when its entry names no start-up timeout.
const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a connection to a tool server could not be opened.
#[derive(Debug, thiserror::Error)]
pub(crate) enum McpConnectionError {
    /// The server's process or its sandbox helper did not become ready.
    #[error("the tool server's process could not start")]
    Start(#[source] io::Error),
    /// The server's entry sets a header the client sets itself.
    #[error("the tool server's entry sets the {name} header, which the client sets itself")]
    ReservedHeader {
        /// The header's name.
        name: String,
    },
    /// The server did not complete the lifecycle's start.
    #[error("the tool server did not complete its start")]
    Initialize(#[source] Box<ClientInitializeError>),
    /// The server did not complete its start within its start-up timeout.
    #[error("the tool server did not start within {timeout:?}")]
    StartupTimedOut {
        /// The start-up timeout.
        timeout: Duration,
    },
    /// The first read of its tools failed.
    #[error("the tool server's tools could not be read")]
    Tools(#[source] McpRequestError),
    /// A stdio server's start failed, and its process was ended; its exit carries the tail of
    /// what it wrote to its error output.
    #[error("the tool server's process failed its start")]
    ProcessFailedStart {
        /// Why the start failed.
        #[source]
        cause: Box<McpConnectionError>,
        /// How the process ended, with its error output's tail.
        exit: Box<ProcessExit>,
    },
}

/// What a connection is: its session, its server's name, the client's shared HTTP client, the
/// shared watches its handler feeds and the release version it declares.
#[derive(Clone)]
pub(crate) struct McpConnectionScope {
    /// The handler and all users of this transport share this identity until it closes.
    pub(super) connection_id: McpConnectionId,
    /// Only address connections that defer to the app consult its sign-in.
    pub(super) sign_in: Option<Arc<ConnectionSignIn>>,
    /// The session the connection serves.
    pub(crate) session_id: SessionId,
    /// The server's name.
    pub(crate) server_name: McpServerName,
    /// The exact binding of a standing connection, so a same-named entry cannot take its calls.
    pub(crate) binding: Option<sidekicks_contracts::mcp::server::McpServerBindingRef>,
    /// A workflow must still be using the declaration under which it opened this connection.
    pub(super) workflow: Option<Arc<WorkflowGrant>>,
    /// The provider's protection for a server launched at Sandboxed.
    pub(super) sandbox: Option<McpServerSandbox>,
    /// A guest connection stays in the distribution in which the session opened it.
    pub(crate) distribution: Option<(
        sidekicks_contracts::place::WslPlace,
        sidekicks_platforms::Spawner,
    )>,
    /// Notifies this conversation's provider when a configured tool list changes.
    pub(crate) changed: Option<Arc<dyn Fn() + Send + Sync>>,
    /// A withdrawn route can finish its calls but no longer lists prompts for the session.
    pub(super) route: Option<Arc<RouteLifetime>>,
    /// The producer that authorized the handshake and any startup listing.
    pub(super) opening_registration: Option<RuntimeBindingId>,
    /// A private resource keeps its grant across pages. A shared transport releases
    /// the original hook as soon as it launches.
    pub(super) opening: Option<McpServerOpening>,
    /// The client's one HTTP client, which a server at an address is reached through.
    pub(crate) http: reqwest::Client,
    /// The listeners of each session's prompts.
    pub(crate) prompt_watchers: Arc<PromptWatchers>,
    /// The tasks the connection follows.
    pub(crate) task_watches: Arc<TaskWatches>,
    /// The daemon's release version, which the client declares to the server.
    pub(crate) release_version: ReleaseVersion,
}

/// How a connection starts: the deadline its start is held to, its tool call limits, the
/// stdio server's process it holds, if any, and the server's endpoint, where it names one.
pub(super) struct McpConnectionStart {
    startup_timeout: Duration,
    startup_deadline: Instant,
    tool_timeout: McpToolTimeout,
    process: Option<StdioProcess>,
    endpoint: Option<McpServerEndpoint>,
    /// Shared with the service so the HTTP worker can retire a changed connection.
    pub(super) closing: CancellationToken,
}

/// The handshake facts a transparent HTTP session renewal must preserve.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct InitializedTasks {
    version: ProtocolVersion,
    can_call: bool,
    can_cancel: bool,
}

impl InitializedTasks {
    pub(super) fn read(version: &ProtocolVersion, reply: &Value) -> Self {
        let tasks = reply.pointer("/result/capabilities/tasks");
        Self {
            version: version.clone(),
            can_call: tasks
                .and_then(|tasks| tasks.pointer("/requests/tools/call"))
                .is_some_and(Value::is_object),
            can_cancel: tasks
                .and_then(|tasks| tasks.get("cancel"))
                .is_some_and(Value::is_object),
        }
    }
}

/// One open connection to a tool server.
pub(crate) struct McpServerConnection {
    pub(super) scope: McpConnectionScope,
    /// Which server this is, stamped on each task it accepts; `None` for a connection at an
    /// address that makes no task-augmented call.
    pub(super) endpoint: Option<McpServerEndpoint>,
    pub(super) service: RunningService<RoleClient, McpClientHandler>,
    pub(super) requests: ServerRequests,
    /// The Tasks protocol the server speaks, `None` when it offers no tasks.
    pub(super) task_generation: Option<McpTaskGeneration>,
    /// Whether the server takes `tasks/cancel`: on a 2025-11-25 server, when it declares
    /// `tasks.cancel`; on a 2026-07-28 server always, since its Tasks extension carries the method.
    pub(super) can_cancel_tasks: bool,
    /// The tool calls in flight, with their runs.
    pub(super) calls: Arc<CallsInFlight>,
    /// All readers share one refresh. A canceled refresh leaves the last revision untouched.
    tools: Mutex<ToolListing>,
    tool_revision: Arc<AtomicU64>,
    /// A stdio server's process, ended when the connection closes or drops.
    pub(super) process: Option<StdioProcess>,
    /// Canceled as the connection starts to close, before its service, so a 2025-11-25 task's
    /// question whose request the close cuts is detached rather than withdrawn.
    closing: CancellationToken,
}

/// The client's side of a connection: what it declares, and the server's requests and
/// notifications it takes.
pub(crate) struct McpClientHandler {
    scope: McpConnectionScope,
    tool_revision: Arc<AtomicU64>,
    calls: Arc<CallsInFlight>,
    activity: Arc<ToolCallActivity>,
    /// The connection's closing mark.
    closing: CancellationToken,
    /// The requests whose answer the transport drops.
    detached: DetachedRequests,
}

/// Only the facts used at dispatch, from a single connection's bounded listing.
#[derive(Clone, Copy, Default)]
pub(super) struct ToolMetadata {
    /// The hints used only for the approval check.
    pub(super) annotations: McpToolAnnotations,
    /// Whether the call needs to request a task on this server.
    pub(super) is_task_tool: bool,
}

#[derive(Default)]
struct ToolListing {
    registration: Option<RuntimeBindingId>,
    revision: u64,
    tools: HashMap<String, ToolMetadata>,
}

impl McpConnectionStart {
    /// A stdio server's start, from now, within `startup_timeout` or the default.
    pub(super) fn stdio(
        startup_timeout: Option<Duration>,
        tool_timeout: McpToolTimeout,
        process: Option<StdioProcess>,
    ) -> Self {
        Self::new(
            startup_timeout,
            tool_timeout,
            process,
            Some(McpServerEndpoint::stdio()),
        )
    }

    /// A start at an address, from now, including the time to obtain request authorization.
    pub(super) fn http(startup_timeout: Option<Duration>, tool_timeout: McpToolTimeout) -> Self {
        Self::new(startup_timeout, tool_timeout, None, None)
    }

    /// Only connections with a stable address digest can make task-augmented HTTP calls.
    pub(super) fn at_address(mut self, digest: &ServerAddressDigest) -> Self {
        self.endpoint = Some(McpServerEndpoint::at_address(digest));
        self
    }

    fn new(
        startup_timeout: Option<Duration>,
        tool_timeout: McpToolTimeout,
        process: Option<StdioProcess>,
        endpoint: Option<McpServerEndpoint>,
    ) -> Self {
        let startup_timeout = startup_timeout.unwrap_or(DEFAULT_STARTUP_TIMEOUT);
        Self {
            startup_timeout,
            closing: CancellationToken::new(),
            // Tokio handles durations beyond the platform's representable clock range.
            startup_deadline: tokio::time::sleep(startup_timeout).deadline(),
            tool_timeout,
            process,
            endpoint,
        }
    }

    /// Holds `process` for the connection's life.
    pub(super) fn hold(&mut self, process: StdioProcess) {
        self.process = Some(process);
    }

    /// Every phase spends the same budget, even across multiple pages of discovery.
    async fn wait_for<T>(&self, work: impl Future<Output = T>) -> Result<T, McpConnectionError> {
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(self.startup_deadline) => {
                Err(McpConnectionError::StartupTimedOut { timeout: self.startup_timeout })
            }
            result = work => Ok(result),
        }
    }

    /// A timeout before the helper hands over its pipes is a launch failure.
    pub(super) async fn launch<T>(
        &self,
        work: impl Future<Output = io::Result<T>>,
    ) -> Result<T, McpConnectionError> {
        self.wait_for(work)
            .await
            .unwrap_or_else(|error| Err(io::Error::new(io::ErrorKind::TimedOut, error)))
            .map_err(McpConnectionError::Start)
    }

    /// Ask the supervisor to kill the process. Only wait for diagnostics within the budget.
    pub(super) async fn end_failed_start(self, error: McpConnectionError) -> McpConnectionError {
        let Some(process) = &self.process else {
            return error;
        };
        match self.wait_for(process.kill()).await {
            Ok(Ok(exit)) => McpConnectionError::ProcessFailedStart {
                cause: Box::new(error),
                exit: Box::new(exit),
            },
            Ok(Err(wait_error)) => {
                tracing::warn!(
                    error = &*wait_error as &(dyn std::error::Error + 'static),
                    "a tool server's process that failed its start could not be waited for"
                );
                error
            }
            Err(_deadline) => error,
        }
    }
}

impl McpServerConnection {
    /// Reuse a client after a renewal, but never for a new sign-in.
    pub(super) async fn has_current_sign_in(&self) -> Result<bool, SignInAuthorizationError> {
        match &self.scope.sign_in {
            None => Ok(true),
            Some(sign_in) => sign_in.is_current().await,
        }
    }

    /// The endpoint stamped on each task this connection accepts. Only a connection that names
    /// one makes a task-augmented call.
    pub(super) fn task_endpoint(&self) -> &McpServerEndpoint {
        self.endpoint
            .as_ref()
            .expect("a connection that makes a task-augmented call names its endpoint")
    }

    /// Opens a connection over `transport`, whose replies already feed `raw`, as `start` says.
    /// Fails when startup or the first tools read fails. A stdio server's process is then
    /// killed and its exit included if it arrives before the deadline.
    pub(super) async fn open<T>(
        transport: T,
        raw: RawReplyCopy,
        scope: McpConnectionScope,
        start: McpConnectionStart,
    ) -> Result<Self, McpConnectionError>
    where
        T: rmcp::transport::Transport<RoleClient> + 'static,
    {
        let tool_revision = Arc::new(AtomicU64::new(1));
        let calls = Arc::new(CallsInFlight::default());
        let activity = Arc::new(ToolCallActivity::new());
        let closing = start.closing.clone();
        let detached = DetachedRequests::default();
        let handler = McpClientHandler {
            scope: scope.clone(),
            tool_revision: Arc::clone(&tool_revision),
            calls: Arc::clone(&calls),
            activity: Arc::clone(&activity),
            closing: closing.clone(),
            detached: Arc::clone(&detached),
        };
        let lifecycle = serve_client_with_lifecycle_and_ct(
            handler,
            RawCopyTransport {
                inner: transport,
                raw: raw.clone(),
                detached,
            },
            ClientLifecycleMode::Auto {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
            closing.clone(),
        );
        // Keep the handshake here and drop it before cleaning up a failed start.
        let result = start.wait_for(pin!(lifecycle)).await;
        let service = match result {
            Ok(Ok(service)) => service,
            Ok(Err(error)) => {
                let error = McpConnectionError::Initialize(Box::new(error));
                return Err(start.end_failed_start(error).await);
            }
            Err(error) => return Err(start.end_failed_start(error).await),
        };
        let info = service.peer().peer_info();
        let initialized = info
            .as_ref()
            .and_then(|info| raw.initialized_tasks(&info.protocol_version));
        let (task_generation, can_cancel_tasks) = match (info.as_ref(), initialized) {
            (Some(info), None)
                if info.protocol_version == ProtocolVersion::V_2026_07_28
                    && info.capabilities.supports_tasks() =>
            {
                (Some(McpTaskGeneration::V2), true)
            }
            (Some(_), Some(tasks))
                if tasks.version == ProtocolVersion::V_2025_11_25 && tasks.can_call =>
            {
                (Some(McpTaskGeneration::V1), tasks.can_cancel)
            }
            _ => (None, false),
        };
        let mut connection = Self {
            requests: ServerRequests {
                peer: service.peer().clone(),
                raw,
                tool_timeout: start.tool_timeout,
                activity,
            },
            scope,
            endpoint: None,
            service,
            task_generation,
            can_cancel_tasks,
            calls,
            tools: Mutex::default(),
            tool_revision,
            process: None,
            closing,
        };
        let registration = connection.scope.opening_registration.take();
        if task_generation == Some(McpTaskGeneration::V1)
            && let Err(error) = start
                .wait_for(connection.list_tools(RequestWait::Startup, registration))
                .await
                .and_then(|result| result.map_err(McpConnectionError::Tools))
        {
            connection.closing.cancel();
            return Err(start.end_failed_start(error).await);
        }
        connection.endpoint = start.endpoint;
        connection.process = start.process;
        Ok(connection)
    }

    /// Closes the connection: it is marked closing, then its transport is closed, which closes a
    /// stdio server's input, the primary way to ask it to stop; then, for a stdio server, its
    /// process is ended as [`StdioProcess::close`] says. Never fails.
    pub(crate) async fn close(&self) {
        self.closing.cancel();
        if let Some(process) = &self.process {
            process.close().await;
        }
    }

    /// Whether this server requires the client to request a task for this tool. Other
    /// generations decide per call, so only a workflow needs to list those tools here.
    pub(super) async fn is_task_tool(&self, tool_name: &str) -> Result<bool, McpRequestError> {
        Ok(self.task_generation == Some(McpTaskGeneration::V1)
            && self.tool(tool_name).await?.0.is_task_tool)
    }

    /// The latest tool hints and task support on this connection. A missing tool makes no
    /// promises. A failed listing propagates its request error and leaves the refresh due.
    pub(super) async fn tool(&self, name: &str) -> Result<(ToolMetadata, u64), McpRequestError> {
        let registration = self.registration().map_err(McpRequestError::Service)?;
        let listing = self.list_tools(RequestWait::Ordinary, registration).await?;
        Ok((
            listing.tools.get(name).copied().unwrap_or_default(),
            listing.revision,
        ))
    }

    /// A tool-list change during approval invalidates the reading, even if another caller has
    /// already refreshed it.
    pub(super) fn has_tool_revision(&self, revision: u64) -> bool {
        self.tool_revision.load(Ordering::Acquire) == revision
    }

    async fn list_tools(
        &self,
        wait: RequestWait,
        registration: Option<RuntimeBindingId>,
    ) -> Result<tokio::sync::MutexGuard<'_, ToolListing>, McpRequestError> {
        let mut listing = self.tools.lock().await;
        let mut revision = self.tool_revision.load(Ordering::Acquire);
        if listing.revision == revision && listing.registration == registration {
            self.require_registration(registration.as_ref())
                .map_err(McpRequestError::Service)?;
            return Ok(listing);
        }
        let mut cursors = PageCursors::default();
        loop {
            let tools = self
                .read_tools(&mut cursors, revision, wait, registration.as_ref())
                .await?;
            self.check_access(registration.as_ref(), None)
                .await
                .map_err(McpRequestError::Service)?;
            let current = self.tool_revision.load(Ordering::Acquire);
            if current == revision {
                *listing = ToolListing {
                    registration,
                    revision,
                    tools,
                };
                return Ok(listing);
            }
            // A notification between pages invalidates the whole read.
            cursors.restart()?;
            revision = current;
        }
    }

    /// Pin one producer across a paged listing or a tool call's rounds of input.
    pub(super) fn registration(&self) -> Result<Option<RuntimeBindingId>, ServiceError> {
        if self.closing.is_cancelled() {
            return Err(ServiceError::TransportClosed);
        }
        if let Some(McpServerOpening::Resource(grant)) = &self.scope.opening {
            return (grant.current)()
                .then(|| Some(grant.origin.registration_id.clone()))
                .ok_or(ServiceError::TransportClosed);
        }
        let Some(route) = &self.scope.route else {
            return Ok(None);
        };
        let binding = self
            .scope
            .binding
            .as_ref()
            .ok_or(ServiceError::TransportClosed)?;
        route.registration(binding).map_err(ServiceError::McpError)
    }

    /// A later registration cannot continue an earlier request on this transport.
    pub(super) fn require_registration(
        &self,
        expected: Option<&RuntimeBindingId>,
    ) -> Result<(), ServiceError> {
        if self.registration()?.as_ref() != expected {
            return Err(ServiceError::TransportClosed);
        }
        Ok(())
    }

    /// Recheck one tool's settings for a call and all settings for discovery.
    /// The workflow guard reads only local account and withdrawal state.
    pub(super) async fn check_access(
        &self,
        expected: Option<&RuntimeBindingId>,
        tool: Option<&str>,
    ) -> Result<(), ServiceError> {
        self.require_registration(expected)?;
        if let Some(route) = &self.scope.route {
            let binding = self
                .scope
                .binding
                .as_ref()
                .ok_or(ServiceError::TransportClosed)?;
            route
                .check(&self.scope.server_name, binding, tool)
                .await
                .map_err(ServiceError::McpError)?;
        } else if let Some(grant) = &self.scope.workflow {
            let binding = self
                .scope
                .binding
                .as_ref()
                .ok_or(ServiceError::TransportClosed)?;
            if !grant.permits_listing(binding).await {
                return Err(ServiceError::TransportClosed);
            }
        }
        self.require_registration(expected)
    }

    async fn read_tools(
        &self,
        cursors: &mut PageCursors,
        revision: u64,
        wait: RequestWait,
        registration: Option<&RuntimeBindingId>,
    ) -> Result<HashMap<String, ToolMetadata>, McpRequestError> {
        let mut readings = HashMap::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor.map(|cursor| json!({ "cursor": cursor }));
            self.check_access(registration, None)
                .await
                .map_err(McpRequestError::Service)?;
            let page = self.requests.send_raw("tools/list", params, wait).await?;
            let tools = page.get("tools").and_then(Value::as_array).ok_or_else(|| {
                McpRequestError::Malformed {
                    method: "tools/list".to_owned(),
                }
            })?;
            for tool in tools {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let is_task_tool = self.task_generation == Some(McpTaskGeneration::V1)
                    && matches!(
                        tool.pointer("/execution/taskSupport")
                            .and_then(Value::as_str),
                        Some("required" | "optional")
                    );
                let annotations = tool
                    .get("annotations")
                    .and_then(|value| McpToolAnnotations::deserialize(value).ok())
                    .unwrap_or_default();
                if !is_task_tool && annotations == McpToolAnnotations::default() {
                    readings.remove(name);
                } else if let Ok(name) = McpToolName::new(name.to_owned()) {
                    readings.insert(
                        name.into_string(),
                        ToolMetadata {
                            annotations,
                            is_task_tool,
                        },
                    );
                }
            }
            let next = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            cursor = cursors.follow("tools/list", next);
            if cursor.is_none() || !self.has_tool_revision(revision) {
                break;
            }
        }
        Ok(readings)
    }
}

impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> InitializeRequestParams {
        let mut capabilities = ClientCapabilities::builder().enable_tasks().build();
        capabilities.elicitation = Some(
            rmcp::model::ElicitationCapability::new()
                .with_form(rmcp::model::FormElicitationCapability::default())
                .with_url(rmcp::model::UrlElicitationCapability::new()),
        );
        InitializeRequestParams::new(
            capabilities,
            Implementation::new("sidekicks-daemon", self.scope.release_version.as_str()),
        )
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        // Open from the request's arrival to its answer, its cancel included, so no call's idle
        // window runs out while the person answers or the question waits its run's turn.
        let _open_question = self.activity.questions.open();
        let params = serde_json::to_value(&request)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        if !is_supported_elicitation(&params) {
            return compose_elicit_result(&params, &QuestionReply::Close(QuestionClose::Declined));
        }
        // rmcp moves the request's `_meta` out of its params into the context.
        let related_task = context.meta.get(RELATED_TASK_META_KEY);
        let ask = async {
            match related_task {
                Some(related) => {
                    // An explicit task association cannot fall back to a plain call.
                    let task_id = related.get("taskId")?.as_str()?;
                    self.scope
                        .task_watches
                        .ask_v1_task_question(&self.scope, task_id, params.clone(), &self.closing)
                        .await
                }
                None => self.calls.ask_newest_call(&self.scope, &params).await,
            }
        };
        // A request the server canceled drops its question, which withdraws it from the card. One
        // the connection's close cut leaves a task's question open for the server's next ask on
        // another connection, and the answer to it is never sent.
        let asked = tokio::select! {
            asked = ask => asked,
            () = context.ct.cancelled() => {
                if self.closing.is_cancelled() && related_task.is_some() {
                    lock(&self.detached).insert(context.id.clone());
                }
                Some(QuestionOutcome::Withdrawn)
            }
        };
        let reply = match asked {
            Some(QuestionOutcome::Replied(reply)) => reply,
            Some(QuestionOutcome::Withdrawn) => {
                return Ok(ElicitResult::new(ElicitationAction::Cancel));
            }
            None => {
                tracing::warn!(
                    server = self.scope.server_name.as_str(),
                    "a tool server asked for input no call or task of the client waits on"
                );
                return Ok(ElicitResult::new(ElicitationAction::Cancel));
            }
        };
        compose_elicit_result(&params, &reply)
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.activity.progressed(params);
        std::future::ready(())
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.tool_revision.fetch_add(1, Ordering::Release);
        if self
            .scope
            .route
            .as_ref()
            .is_none_or(|route| route.is_current())
            && let Some(changed) = &self.scope.changed
        {
            changed();
        }
        std::future::ready(())
    }

    fn on_prompt_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        self.scope.prompt_watchers.notify(self.scope.session_id);
        std::future::ready(())
    }

    fn on_task_status(
        &self,
        params: TaskStatusNotificationParams,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        let task = params.task.task;
        self.scope.task_watches.wake(
            &self.scope,
            McpTaskGeneration::V2,
            &task.task_id,
            task.status_message.as_deref(),
        );
        std::future::ready(())
    }

    fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + MaybeSendFuture + '_ {
        if notification.method == V1_TASK_STATUS_METHOD
            && let Some(params) = notification.params.as_ref()
            && let Some(task_id) = params.get("taskId").and_then(Value::as_str)
        {
            self.scope.task_watches.wake(
                &self.scope,
                McpTaskGeneration::V1,
                task_id,
                params.get("statusMessage").and_then(Value::as_str),
            );
        }
        std::future::ready(())
    }
}

// The one composer's result for `reply` to `params`, `accept` with content or `decline` or
// `cancel` with none, in rmcp's own type.
fn compose_elicit_result(params: &Value, reply: &QuestionReply) -> Result<ElicitResult, ErrorData> {
    serde_json::from_value(compose_elicitation_result(params, reply))
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))
}
