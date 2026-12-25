//! One configured server per admitted provider conversation. The provider still owns its
//! configuration, policy, hooks and tool names. Only a request on its authenticated entry
//! opens the actual transport, shared by discovery, resource reads and tool calls.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rmcp::ErrorData;
use rmcp::model::{
    CallToolRequestParams, ClientRequest, InitializeResult, ListToolsRequest, ServerResult, Tool,
};
use rmcp::service::ServiceError;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::resources::McpServerReach;
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpListedTool, McpServerReading, McpServerStatusEmission,
    McpServerStatusSink, McpToolAnnotations, SessionSwitchOffs,
};
use sidekicks_provider::port::tool_call_status_publisher::ToolCallStatusPublisher;
use sidekicks_provider::port::tool_server_route::{
    FrontedConnection, FrontedServer, ToolServerProxy,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};

use crate::client::connection::McpServerConnection;
use crate::client::connection::standing::McpStandingConnection;
use crate::client::dispatch::McpToolDispatch;
use crate::client::dispatch::agent::{AgentCallResult, AgentCalls, AgentDispatch, CallStatus};
use crate::client::poll::{PollError as _, PollFailure, classify_failure};
use crate::client::requests::{PageCursors, RequestWait};
use crate::client::{ConnectionOwner, McpClient, StandingKey};
use crate::sign_in::service::SignInService;

/// The front of the provider's configured servers, registered on the daemon's tool routes.
pub struct McpProxy(Arc<ProxyServices>);

/// Shared by live routes and by the startup sweep for its background notifications.
pub(super) struct ProxyServices {
    client: Arc<McpClient>,
    dispatch: Arc<McpToolDispatch>,
    sign_ins: Arc<SignInService>,
    spawner: Spawner,
    statuses: Arc<PortRegistration<Arc<dyn ToolCallStatusPublisher>>>,
    /// Foreground waits and the conversation's held result notifications.
    pub(super) calls: Arc<dyn AgentCalls>,
}

/// A configured route, with no transport until its provider completes its policy checks.
pub(crate) struct ConfiguredServer {
    services: Arc<ProxyServices>,
    server: FrontedServer,
    key: StandingKey,
    standing: McpStandingConnection,
    opening: tokio::sync::Mutex<()>,
    route: Arc<RouteLifetime>,
    status: Mutex<McpServerStatusEmission>,
    listing: Mutex<ToolPages>,
    changed: Arc<dyn Fn() + Send + Sync>,
}

/// A connection can outlast its registration while an accepted task finishes. New work
/// requires both the original registration and the original declaration to remain live.
pub(super) struct RouteLifetime {
    retired: AtomicBool,
    declaration: Option<McpBindingLifetime>,
    overrides: Option<Arc<[McpToolOverride]>>,
    status: Option<Weak<dyn McpServerStatusSink>>,
}

impl RouteLifetime {
    /// A remove and re-add invalidates the old route even before the provider refreshes.
    pub(super) fn is_current(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self
                .declaration
                .as_ref()
                .is_none_or(McpBindingLifetime::is_current)
    }

    /// A queued call can lose a grant while waiting for a listing or receipt. Recheck
    /// withdrawals only, never expanding the original conversation's tool filters.
    pub(super) async fn check(
        &self,
        name: &McpServerName,
        binding: &McpServerBindingRef,
        tool: Option<&str>,
    ) -> Result<(), ErrorData> {
        if !self.is_current() {
            return Err(closed());
        }
        let Some(status) = &self.status else {
            return Ok(());
        };
        let sink = status.upgrade().ok_or_else(closed)?;
        if sink
            .read_servers_off_for_runs()
            .await
            .map_err(|error| ErrorData::internal_error(error, None))?
            .contains(binding)
            || match sink.read_switch_offs().await {
                SessionSwitchOffs::Project => false,
                SessionSwitchOffs::Chat(names) => names.contains(name),
                SessionSwitchOffs::Unread => {
                    return Err(ErrorData::internal_error(
                        "The session's tool server settings are unavailable",
                        None,
                    ));
                }
            }
        {
            return Err(ErrorData::invalid_request(
                "This server is switched off",
                None,
            ));
        }
        if let (Some(declaration), Some(original), Some(tool)) =
            (&self.declaration, &self.overrides, tool)
        {
            let settings = sink
                .read_tool_overrides(HashMap::from([(name.clone(), binding.clone())]))
                .await
                .map_err(|error| ErrorData::internal_error(error, None))?;
            if settings.lifetimes.get(name) != Some(declaration) {
                return Err(closed());
            }
            let before = original.iter().find(|row| row.tool_name.as_str() == tool);
            let now = settings
                .overrides
                .get(name)
                .and_then(|rows| rows.iter().find(|row| row.tool_name.as_str() == tool));
            if now.and_then(|row| row.enabled) == Some(false)
                || (before.and_then(|row| row.enabled) == Some(true)
                    && now.and_then(|row| row.enabled) != Some(true))
                || before.and_then(|row| row.approval_mode) != now.and_then(|row| row.approval_mode)
            {
                return Err(ErrorData::invalid_request(
                    "The tool's permission settings changed. Try again on the updated connection.",
                    None,
                ));
            }
        }
        if !self.is_current() {
            return Err(closed());
        }
        Ok(())
    }
}

// Only publish a list after the provider reads the final page. Cap a broken cursor chain
// exactly as for prompt and resource discovery.
#[derive(Default)]
struct ToolPages {
    cursors: PageCursors,
    next: Option<String>,
    tools: Vec<McpListedTool>,
}

impl McpProxy {
    /// Registers the notification path before recovery starts following held tasks.
    pub fn new(
        client: Arc<McpClient>,
        dispatch: Arc<McpToolDispatch>,
        sign_ins: Arc<SignInService>,
        spawner: Spawner,
        statuses: Arc<PortRegistration<Arc<dyn ToolCallStatusPublisher>>>,
        calls: Arc<dyn AgentCalls>,
    ) -> Result<Self, PortRegistrationError> {
        let services = Arc::new(ProxyServices {
            client,
            dispatch,
            sign_ins,
            spawner,
            statuses,
            calls,
        });
        services.client.proxy.register(Arc::downgrade(&services))?;
        Ok(Self(services))
    }
}

impl ProxyServices {
    /// Routes live notices to the same row after a restart.
    pub(super) fn call_status(
        &self,
        session_id: SessionId,
        tool_call_id: ToolCallId,
    ) -> CallStatus {
        CallStatus {
            session_id,
            tool_call_id,
            publisher: self.statuses.port().cloned(),
            progress: None,
        }
    }
}

impl ToolServerProxy for McpProxy {
    fn signed_in<'a>(&'a self, server: &'a FrontedServer) -> BoxFuture<'a, bool> {
        async move {
            let McpServerReach::Address {address, headers, ..} = &server.reach else {
                return false;
            };
            if headers.iter().any(|(key, _)| key.eq_ignore_ascii_case("authorization")) {
                return false;
            }
            match self.0.sign_ins.holds_sign_in(address).await {
                Ok(held) => held,
                Err(error) => {
                    tracing::warn!(server = server.provider_name.as_str(), %error, "could not read the tool server's sign-in");
                    false
                }
            }
        }.boxed()
    }

    fn bind(
        &self,
        session_id: SessionId,
        server: FrontedServer,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<dyn FrontedConnection> {
        let client = &self.0.client;
        let mut state = lock(&client.standing);
        let mut key = (
            session_id,
            server.provider_name.as_str().to_owned(),
            ConnectionOwner::Session,
        );
        // Parallel spawns of the same session cannot share a child's environment or a grant.
        // The first registration also serves a task waiting for its endpoint after restart.
        if state.fronts.contains_key(&key)
            || state
                .connections
                .get(&key)
                .is_some_and(|(standing, _)| standing.current().is_some())
        {
            key.2 = ConnectionOwner::Parallel(mint_uuid_v7());
        }
        let standing =
            if client.stopping.is_cancelled() || state.closed_sessions.contains(&session_id) {
                McpStandingConnection::already_closed(client.stopping.clone())
            } else {
                state
                    .connections
                    .entry(key.clone())
                    .or_insert_with(|| McpStandingConnection::new(client.stopping.clone()))
                    .0
                    .clone()
            };
        let status = Mutex::new(McpServerStatusEmission {
            server_name: server.provider_name.clone(),
            reading: McpServerReading::Observed(McpServerStatus::Starting),
            failure_text: None,
            tools: None,
        });
        let connection = Arc::new(ConfiguredServer {
            services: Arc::clone(&self.0),
            route: Arc::new(RouteLifetime {
                retired: AtomicBool::new(false),
                declaration: server.lifetime.clone(),
                overrides: server.live_overrides.clone(),
                status: server.status.as_ref().map(Arc::downgrade),
            }),
            server,
            key: key.clone(),
            standing,
            opening: tokio::sync::Mutex::new(()),
            status,
            listing: Mutex::default(),
            changed,
        });
        state.fronts.insert(key, Arc::downgrade(&connection));
        connection
    }
}

impl McpClient {
    /// Reopens the selected live leg's configured transport. A provider-owned connection
    /// returns `None` so its driver can use its native reconnect operation.
    pub async fn reconnect(
        &self,
        session_id: SessionId,
        binding_id: &RuntimeBindingId,
        binding: &McpServerBindingRef,
    ) -> Option<Result<(), String>> {
        let server = self.fronts(session_id).into_iter().find(|front| {
            front.route.is_current()
                && front.server.binding == *binding
                && front
                    .server
                    .status
                    .as_ref()
                    .and_then(|sink| sink.binding_id())
                    .as_ref()
                    == Some(binding_id)
        })?;
        Some(server.reconnect().await)
    }

    fn fronts(&self, session_id: SessionId) -> Vec<Arc<ConfiguredServer>> {
        lock(&self.standing)
            .fronts
            .iter()
            .filter(|((session, _, _), _)| *session == session_id)
            .filter_map(|(_, weak)| Weak::upgrade(weak))
            .collect()
    }

    /// Resolve a saved hook against the exact admitted route, including parallel forks.
    /// Fails if the route was replaced, retired, disabled or cannot open this tool.
    pub(super) async fn hook_connection(
        &self,
        session_id: SessionId,
        name: &McpServerName,
        tool: &str,
        grant: &Arc<dyn FrontedConnection>,
    ) -> Result<McpStandingConnection, ErrorData> {
        let front = self
            .fronts(session_id)
            .into_iter()
            .find(|front| {
                let registered: Arc<dyn FrontedConnection> = front.clone();
                front.server.provider_name == *name
                    && front.server.lifetime.is_some()
                    && Arc::ptr_eq(&registered, grant)
            })
            .ok_or_else(closed)?;
        front.open_for_tool(tool).await?;
        Ok(front.standing.clone())
    }

    /// A resource chosen on the provider's reported server uses its authenticated connection.
    pub(super) async fn configured_resource(
        &self,
        session_id: SessionId,
        binding: &McpServerBindingRef,
        reach: &McpServerReach,
    ) -> Result<Option<Arc<McpServerConnection>>, ErrorData> {
        let front = self.fronts(session_id).into_iter().find(|front| {
            front.route.is_current()
                && front.server.binding == *binding
                && &front.server.reach == reach
        });
        match front {
            Some(front) => front.open(false, None).await.map(Some),
            None => Ok(None),
        }
    }
}

impl Drop for ConfiguredServer {
    fn drop(&mut self) {
        let client = &self.services.client;
        let replaced = {
            let mut state = lock(&client.standing);
            state.fronts.remove(&self.key);
            // The session's first feed can already have a resumed task waiting for a new
            // connection, so withdraw its transport without closing that feed.
            if self.key.2 == ConnectionOwner::Session {
                state
                    .connections
                    .get(&self.key)
                    .and_then(|(_, feed)| feed.publish(None))
            } else {
                state
                    .connections
                    .remove(&self.key)
                    .and_then(|(_, feed)| feed.publish(None))
            }
        };
        if let Some(connection) = replaced {
            client.prompt_watchers.notify(self.key.0);
            client
                .closings
                .spawn(async move { connection.close().await });
        }
    }
}

impl ConfiguredServer {
    fn allows(&self, name: &str) -> bool {
        self.server
            .enabled_tools
            .as_ref()
            .is_none_or(|enabled| enabled.iter().any(|tool| tool == name))
            && !self.server.disabled_tools.iter().any(|tool| tool == name)
    }

    fn report(
        &self,
        status: McpServerStatus,
        failure: Option<String>,
        tools: Option<Vec<McpListedTool>>,
    ) {
        let current = {
            let mut reading = lock(&self.status);
            reading.reading = McpServerReading::Observed(status);
            reading.failure_text = failure;
            reading.tools = tools;
            reading.clone()
        };
        if self.route.is_current()
            && let Some(sink) = &self.server.status
        {
            sink.report_status(current);
        }
    }

    async fn open_for_tool(&self, name: &str) -> Result<(), ErrorData> {
        if !self.allows(name) {
            return Err(ErrorData::invalid_request(
                "This tool is switched off",
                None,
            ));
        }
        self.open(false, Some(name)).await?;
        if !self.route.is_current() {
            return Err(closed());
        }
        Ok(())
    }

    async fn open(
        &self,
        reconnect: bool,
        tool: Option<&str>,
    ) -> Result<Arc<McpServerConnection>, ErrorData> {
        let _opening = self.opening.lock().await;
        if !self.route.is_current() || self.standing.is_stopping() || self.standing.is_closed() {
            return Err(closed());
        }
        let client = &self.services.client;
        let name = self.server.provider_name.clone();
        self.route.check(&name, &self.server.binding, tool).await?;
        if !reconnect && let Some(live) = self.standing.current() {
            if live.service.is_closed() {
                return Err(self.request_error(ServiceError::TransportClosed));
            }
            return Ok(live);
        }
        self.report(McpServerStatus::Starting, None, None);
        if reconnect && matches!(self.server.reach, McpServerReach::Stdio { .. }) {
            let previous = lock(&client.standing)
                .connections
                .get(&self.key)
                .and_then(|(_, feed)| feed.publish(None));
            if let Some(previous) = previous {
                previous.close().await;
            }
        }
        let mut scope = client.connection_scope(self.key.0, name);
        scope.binding = Some(self.server.binding.clone());
        scope.changed = Some(Arc::clone(&self.changed));
        scope.route = Some(Arc::clone(&self.route));
        let opening = McpServerConnection::reach(
            scope,
            self.server.reach.clone(),
            &self.services.spawner,
            Some(&self.services.sign_ins),
        );
        let opened = tokio::select! {
            biased;
            () = client.stopping.cancelled() => return Err(closed()),
            () = self.standing.closed() => return Err(closed()),
            result = opening => result,
        };
        let connection = match opened {
            Ok(connection) => Arc::new(connection),
            Err(error) => {
                let needs_auth =
                    matches!(classify_failure(error.as_ref()), PollFailure::SignInRefused);
                let (status, message) = if needs_auth {
                    (
                        McpServerStatus::NeedsAuth,
                        "The tool server needs a sign-in",
                    )
                } else {
                    (
                        McpServerStatus::Failed,
                        "The tool server could not be reached",
                    )
                };
                self.report(status, Some(message.to_owned()), None);
                return Err(ErrorData::internal_error(message, None));
            }
        };
        let published = lock(&client.standing)
            .connections
            .get(&self.key)
            .filter(|_| self.route.is_current())
            .map(|(_, feed)| feed.publish(Some(Arc::clone(&connection))));
        match published {
            None => {
                connection.close().await;
                return Err(closed());
            }
            Some(Some(previous)) => previous.close().await,
            Some(None) => {}
        }
        *lock(&self.listing) = ToolPages::default();
        self.report(McpServerStatus::Connected, None, None);
        client.prompt_watchers.notify(self.key.0);
        Ok(connection)
    }

    /// A refusal to sign in or a closed transport changes the connection's own status.
    pub(super) fn report_failure(&self, failure: PollFailure) {
        let status = match failure {
            PollFailure::SignInRefused => McpServerStatus::NeedsAuth,
            PollFailure::ConnectionClosed => McpServerStatus::Failed,
            PollFailure::TaskIdRejected { .. }
            | PollFailure::Permanent { .. }
            | PollFailure::NoAnswer
            | PollFailure::ErrorAnswer => return,
        };
        self.report(status, None, None);
    }

    fn request_error(&self, error: ServiceError) -> ErrorData {
        self.report_failure(error.poll_failure());
        if let ServiceError::McpError(error) = error {
            return error;
        }
        ErrorData::internal_error("The tool server did not answer", None)
    }

    fn tools(&self, tools: &[Tool]) -> Vec<McpListedTool> {
        tools
            .iter()
            .filter(|tool| self.allows(&tool.name))
            .filter_map(|tool| {
                let mut listed = McpListedTool::bound(
                    tool.name.to_string(),
                    tool.description.as_deref().map(str::to_owned),
                )?;
                if let Some(hints) = &tool.annotations {
                    listed.annotations = McpToolAnnotations {
                        read_only_hint: hints.read_only_hint,
                        destructive_hint: hints.destructive_hint,
                        open_world_hint: hints.open_world_hint,
                    };
                }
                Some(listed)
            })
            .collect()
    }
}

impl FrontedConnection for ConfiguredServer {
    fn matches(&self, server: &FrontedServer) -> bool {
        self.route.is_current()
            && self.server.binding == server.binding
            && self.server.lifetime == server.lifetime
            && self.server.live_overrides == server.live_overrides
            && self.server.provider_name == server.provider_name
            && self.server.reach == server.reach
            && self.server.enabled_tools == server.enabled_tools
            && self.server.disabled_tools == server.disabled_tools
    }

    fn retire(&self) {
        self.route.retired.store(true, Ordering::Release);
        self.services.client.prompt_watchers.notify(self.key.0);
    }

    fn status(&self) -> McpServerStatusEmission {
        lock(&self.status).clone()
    }

    fn reconnect(&self) -> BoxFuture<'_, Result<(), String>> {
        async move {
            let connection = self
                .open(true, None)
                .await
                .map_err(|error| error.message.to_string())?;
            if connection
                .service
                .peer()
                .peer_info()
                .is_some_and(|info| info.capabilities.tools.is_some())
            {
                let (tools, _) = connection
                    .requests
                    .list_every_page(
                        "tools/list",
                        |params| {
                            ClientRequest::ListToolsRequest(ListToolsRequest::with_param(params))
                        },
                        |response| {
                            let ServerResult::ListToolsResult(page) = response else {
                                return None;
                            };
                            Some((page.tools, page.next_cursor))
                        },
                    )
                    .await
                    .map_err(|error| self.request_error(error).message.to_string())?;
                self.report(McpServerStatus::Connected, None, Some(self.tools(&tools)));
            }
            (self.changed)();
            Ok(())
        }
        .boxed()
    }

    fn initialize(&self) -> BoxFuture<'_, Result<InitializeResult, ErrorData>> {
        async move {
            let connection = self.open(false, None).await?;
            let mut info = connection
                .service
                .peer()
                .peer_info()
                .map(Arc::unwrap_or_clone)
                .ok_or_else(closed)?;
            // Tasks and questions are answered by this client, before returning a normal
            // tool result. The provider only receives the notifications the front forwards.
            info.capabilities.extensions = None;
            info.capabilities.experimental = None;
            info.capabilities.logging = None;
            if let Some(resources) = &mut info.capabilities.resources {
                resources.subscribe = None;
                resources.list_changed = None;
            }
            if let Some(prompts) = &mut info.capabilities.prompts {
                prompts.list_changed = None;
            }
            if let Some(tools) = &mut info.capabilities.tools {
                tools.list_changed = Some(true);
            }
            let mut result = InitializeResult::new(info.capabilities);
            if let Some(server) = info.server_info {
                result.server_info = server;
            }
            result.instructions = info.instructions;
            result.meta = info.meta;
            Ok(result)
        }
        .boxed()
    }

    fn read(&self, request: ClientRequest) -> BoxFuture<'_, Result<ServerResult, ErrorData>> {
        async move {
            let connection = self.open(false, None).await?;
            let cursor = if let ClientRequest::ListToolsRequest(page) = &request {
                page.params
                    .as_ref()
                    .and_then(|params| params.cursor.clone())
            } else {
                None
            };
            let mut result = connection
                .requests
                .send_request(request, RequestWait::Ordinary)
                .await
                .map_err(|error| self.request_error(error))?;
            if let ServerResult::ListToolsResult(page) = &mut result {
                page.tools.retain(|tool| self.allows(&tool.name));
                let mut listing = lock(&self.listing);
                if cursor.is_none() {
                    *listing = ToolPages::default();
                }
                if cursor == listing.next {
                    listing.tools.extend(self.tools(&page.tools));
                    page.next_cursor = listing
                        .cursors
                        .follow("tools/list", page.next_cursor.take());
                    listing.next.clone_from(&page.next_cursor);
                    if listing.next.is_none() {
                        let tools = std::mem::take(&mut listing.tools);
                        drop(listing);
                        self.report(McpServerStatus::Connected, None, Some(tools));
                    }
                }
            }
            Ok(result)
        }
        .boxed()
    }

    fn call(
        self: Arc<Self>,
        run_id: RunId,
        tool_call_id: ToolCallId,
        request: CallToolRequestParams,
        progress: tokio::sync::watch::Sender<Option<rmcp::model::ProgressNotificationParam>>,
    ) -> BoxFuture<'static, AgentCallResult> {
        async move {
            self.open_for_tool(&request.name).await?;
            let mut status = self.services.call_status(self.key.0, tool_call_id);
            status.progress = Some(progress);
            AgentDispatch {
                dispatch: Arc::clone(&self.services.dispatch),
                client: Arc::clone(&self.services.client),
                standing: self.standing.clone(),
                status,
                run_id,
                server: Some(Arc::clone(&self)),
            }
            .start(
                self.server.provider_name.as_str().to_owned(),
                request,
                self.services.calls.as_ref(),
            )
            .await
        }
        .boxed()
    }
}

fn closed() -> ErrorData {
    ErrorData::internal_error("The session's tool connections closed", None)
}
