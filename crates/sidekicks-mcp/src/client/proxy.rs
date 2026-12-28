//! One configured server per admitted provider conversation. The provider still owns its
//! configuration, policy, hooks and tool names. Only a request on its authenticated entry
//! opens the actual transport, shared by discovery, resource reads and tool calls.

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
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::agent_tools::AgentToolCaller;
use sidekicks_provider::driver::mcp_server::resources::{McpServerOpening, McpServerReach};
use sidekicks_provider::driver::mcp_server::status::{
    McpBindingLifetime, McpListedTool, McpServerReading, McpServerStatusEmission,
    McpServerStatusProducer, McpServerStatusSink, McpToolAnnotations,
};
use sidekicks_provider::port::agent_hook::HookDispatch;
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

mod exit;
mod grants;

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
    /// Stable caller and tool permissions. Only a keyed digest may leave memory.
    pub(super) task_grant: Option<blake3::Hash>,
    retired: AtomicBool,
    declaration: Option<McpBindingLifetime>,
    launch_revision: Option<blake3::Hash>,
    overrides: Option<Arc<[McpToolOverride]>>,
    status: Option<Weak<dyn McpServerStatusSink>>,
}

impl RouteLifetime {
    /// A replacement can retain the same registration but own different routes.
    pub(super) fn belongs_to(&self, producer: &McpServerStatusProducer) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.ptr_eq(&Arc::downgrade(producer)))
    }

    /// A remove and re-add invalidates the old route even before the provider refreshes.
    pub(super) fn is_current(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self
                .declaration
                .as_ref()
                .is_none_or(McpBindingLifetime::is_current)
    }

    /// Capture the producer before waiting for an open, policy or a reply. The
    /// producer can change while the declaration remains live. Refuse a retired route.
    pub(super) fn registration(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<Option<RuntimeBindingId>, ErrorData> {
        if !self.is_current() {
            return Err(closed());
        }
        let Some(status) = &self.status else {
            return self
                .launch_revision
                .is_none()
                .then_some(None)
                .ok_or_else(closed);
        };
        let sink = status.upgrade().ok_or_else(closed)?;
        let id = sink.binding_id();
        sink.permits_binding(binding)
            .then_some(id)
            .ok_or_else(closed)
    }
}

// Only publish a list after the provider reads the final page. Cap a broken cursor chain
// exactly as for prompt and resource discovery.
#[derive(Default)]
struct ToolPages {
    registration: Option<RuntimeBindingId>,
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
        run_id: RunId,
        tool_call_id: ToolCallId,
    ) -> CallStatus {
        CallStatus {
            session_id,
            run_id,
            tool_call_id,
            opening_tool_name: None,
            publisher: self.statuses.port().cloned(),
            progress: None,
        }
    }
}

impl ToolServerProxy for McpProxy {
    fn signed_in<'a>(&'a self, server: &'a FrontedServer) -> BoxFuture<'a, bool> {
        async move {
            let McpServerReach::Address {
                address, headers, ..
            } = &server.reach
            else {
                return false;
            };
            if headers
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("authorization"))
            {
                return false;
            }
            match self.0.sign_ins.holds_sign_in(address).await {
                Ok(held) => held,
                Err(error) => {
                    tracing::warn!(
                        server = server.provider_name.as_str(),
                        error = &*error as &(dyn std::error::Error + 'static),
                        "could not read the tool server's sign-in"
                    );
                    false
                }
            }
        }
        .boxed()
    }

    fn bind(
        &self,
        session_id: SessionId,
        server: FrontedServer,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<dyn FrontedConnection> {
        let client = &self.0.client;
        let task_grant = RouteLifetime::task_grant(&server);
        let mut state = lock(&client.standing);
        let mut key = (
            session_id,
            server.provider_name.as_str().to_owned(),
            ConnectionOwner::Session,
        );
        // Parallel spawns of the same session cannot share a child's environment or a grant.
        // Recovery listens to the session feed and may match any live registration.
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
                task_grant,
                retired: AtomicBool::new(false),
                declaration: server.lifetime.clone(),
                launch_revision: server.launch_revision,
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
    /// Capture the exact registration before awaiting policy. Multiple registrations
    /// with the same identity cannot be reconnected safely.
    pub(crate) fn registered_front(
        &self,
        session_id: SessionId,
        binding_id: &RuntimeBindingId,
        binding: &McpServerBindingRef,
    ) -> Result<Option<Arc<ConfiguredServer>>, ErrorData> {
        let mut matches = self
            .fronts(session_id)
            .into_iter()
            .filter(|front| front.server.binding == *binding && front.is_registered(binding_id));
        let first = matches.next();
        if matches.next().is_some() {
            return Err(closed());
        }
        Ok(first)
    }

    fn fronts(&self, session_id: SessionId) -> Vec<Arc<ConfiguredServer>> {
        lock(&self.standing)
            .fronts
            .iter()
            .filter(|((session, _, _), _)| *session == session_id)
            .filter_map(|(_, weak)| Weak::upgrade(weak))
            .collect()
    }

    // Resolve the grant selected by this provider, even with identical parallel forks.
    fn admitted_front(
        &self,
        session_id: SessionId,
        grant: &Arc<dyn FrontedConnection>,
    ) -> Option<Arc<ConfiguredServer>> {
        self.fronts(session_id).into_iter().find(|front| {
            let registered: Arc<dyn FrontedConnection> = front.clone();
            Arc::ptr_eq(&registered, grant)
        })
    }

    /// Resolve a saved hook against the exact admitted route, including parallel forks.
    /// Fails if the route was replaced, retired, disabled or cannot open this tool.
    pub(super) async fn hook_connection(
        &self,
        session_id: SessionId,
        name: &McpServerName,
        tool: &str,
        grant: &Arc<dyn FrontedConnection>,
        hook: &HookDispatch,
    ) -> Result<(McpStandingConnection, Arc<McpServerConnection>), ErrorData> {
        let front = self
            .admitted_front(session_id, grant)
            .filter(|front| front.server.provider_name == *name && front.server.lifetime.is_some())
            .ok_or_else(closed)?;
        let connection = front.open_for_tool(tool, Some(hook)).await?;
        Ok((front.standing.clone(), connection))
    }

    /// A resource chosen on the provider's reported server uses its authenticated connection.
    pub(super) async fn configured_resource(
        &self,
        session_id: SessionId,
        binding: &McpServerBindingRef,
        reach: &McpServerReach,
        grant: &Arc<dyn FrontedConnection>,
    ) -> Result<Arc<McpServerConnection>, ErrorData> {
        let front = self
            .admitted_front(session_id, grant)
            .filter(|front| front.server.binding == *binding && &front.server.reach == reach)
            .ok_or_else(closed)?;
        front.open(None, None, None).await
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
            client.registration_changed(&self.key);
            client.prompt_watchers.notify(self.key.0);
            client
                .closings
                .spawn(async move { connection.close().await });
        }
    }
}

impl ConfiguredServer {
    /// Check the captured leg again after any wait on a policy read.
    pub(crate) fn is_registered(&self, binding_id: &RuntimeBindingId) -> bool {
        self.route
            .registration(&self.server.binding)
            .is_ok_and(|id| id.as_ref() == Some(binding_id))
    }

    // A late page or failure must not update a replacement's listing or status.
    fn check_reply(
        &self,
        connection: &Arc<McpServerConnection>,
        registration: Option<&RuntimeBindingId>,
    ) -> Result<(), ErrorData> {
        if !self.standing.is_stopping()
            && !self.standing.is_closed()
            && connection.require_registration(registration).is_ok()
            && self
                .standing
                .current()
                .is_some_and(|live| Arc::ptr_eq(&live, connection))
        {
            Ok(())
        } else {
            Err(closed())
        }
    }

    /// Reopens this particular registration without repeating any tool call.
    pub(crate) async fn reconnect(&self, binding_id: &RuntimeBindingId) -> Result<(), String> {
        let connection = self
            .open(Some(binding_id), None, None)
            .await
            .map_err(|error| error.message.to_string())?;
        if connection
            .service
            .peer()
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_some())
        {
            self.check_reply(&connection, Some(binding_id))
                .map_err(|error| error.message.to_string())?;
            let result = connection
                .list_every_page(
                    "tools/list",
                    Some(binding_id),
                    |params| ClientRequest::ListToolsRequest(ListToolsRequest::with_param(params)),
                    |response| {
                        let ServerResult::ListToolsResult(page) = response else {
                            return None;
                        };
                        Some((page.tools, page.next_cursor))
                    },
                )
                .await;
            let _opening = self.opening.lock().await;
            self.route
                .check(&self.server.provider_name, &self.server.binding, None)
                .await
                .map_err(|error| error.message.to_string())?;
            self.check_reply(&connection, Some(binding_id))
                .map_err(|error| error.message.to_string())?;
            let (tools, _) =
                result.map_err(|error| self.request_error(error).message.to_string())?;
            self.report(McpServerStatus::Connected, None, Some(self.tools(&tools)));
        }
        (self.changed)();
        Ok(())
    }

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
        // A late listing or transport error cannot replace the process's last words.
        if status != McpServerStatus::Starting
            && failure.is_none()
            && self
                .standing
                .current()
                .is_some_and(|live| live.process_ended())
        {
            return;
        }
        let current = {
            let mut reading = lock(&self.status);
            reading.reading = McpServerReading::Observed(status);
            reading.failure_text = failure;
            reading.tools = tools;
            reading.clone()
        };
        if self.route.registration(&self.server.binding).is_ok()
            && let Some(sink) = &self.server.status
        {
            sink.report_status(current);
        }
    }

    async fn open_for_tool(
        &self,
        name: &str,
        hook: Option<&HookDispatch>,
    ) -> Result<Arc<McpServerConnection>, ErrorData> {
        if !self.allows(name) {
            return Err(ErrorData::invalid_request(
                "This tool is switched off",
                None,
            ));
        }
        self.open(None, Some(name), hook).await
    }

    async fn open(
        &self,
        reconnect: Option<&RuntimeBindingId>,
        tool: Option<&str>,
        hook: Option<&HookDispatch>,
    ) -> Result<Arc<McpServerConnection>, ErrorData> {
        let binding = &self.server.binding;
        let registration = self.route.registration(binding)?;
        if reconnect.is_some() && reconnect != registration.as_ref() {
            return Err(closed());
        }
        let still_registered = || {
            !self.standing.is_stopping()
                && !self.standing.is_closed()
                && self
                    .route
                    .registration(binding)
                    .is_ok_and(|id| id == registration)
        };
        let _opening = self.opening.lock().await;
        if !still_registered() {
            return Err(closed());
        }
        let client = &self.services.client;
        let name = self.server.provider_name.clone();
        self.route.check(&name, &self.server.binding, tool).await?;
        if !still_registered() {
            return Err(closed());
        }
        if reconnect.is_none()
            && let Some(live) = self.standing.current()
        {
            let same_grant = live.has_current_sign_in().await;
            if !still_registered() {
                return Err(closed());
            }
            if same_grant.map_err(|error| {
                self.report_failure(&classify_failure(&error));
                ErrorData::internal_error(error.to_string(), None)
            })? {
                if live.service.is_closed() || live.process_ended() {
                    return Err(self.request_error(ServiceError::TransportClosed));
                }
                return Ok(live);
            }
        }
        if let Some(hook) = hook {
            // Reuse checks its actor after tool selection. A fresh connection
            // needs permission before starting the server as well.
            hook.verify().await.map_err(|error| {
                tracing::debug!(
                    error = &RedactedError::new(&error) as &(dyn std::error::Error + 'static),
                    "the hook lost admission before the tool server opened"
                );
                closed()
            })?;
            if !still_registered() {
                return Err(closed());
            }
        }
        self.report(McpServerStatus::Starting, None, None);
        let verify = || async {
            let result = self
                .route
                .check(&self.server.provider_name, binding, tool)
                .await;
            if result.is_err() && still_registered() {
                self.report(McpServerStatus::Failed, None, None);
            }
            result
        };
        if reconnect.is_some() && matches!(self.server.reach, McpServerReach::Stdio { .. }) {
            let previous = lock(&client.standing)
                .connections
                .get(&self.key)
                .and_then(|(_, feed)| feed.publish(None));
            if let Some(previous) = previous {
                previous.close().await;
                if !still_registered() {
                    return Err(closed());
                }
                verify().await?;
            }
        }
        if !still_registered() {
            return Err(closed());
        }
        let mut scope = client.connection_scope(self.key.0, name);
        scope.binding = Some(self.server.binding.clone());
        scope.changed = Some(Arc::clone(&self.changed));
        scope.route = Some(Arc::clone(&self.route));
        scope.opening_registration = registration.clone();
        scope.opening = hook.cloned().map(McpServerOpening::Hook);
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
        // A switch or declaration may have changed during initialization.
        if let Err(error) = verify().await {
            if let Ok(connection) = opened {
                connection.close().await;
            }
            return Err(error);
        }
        let connection = match opened {
            Ok(connection) => Arc::new(connection),
            Err(_) if !still_registered() => return Err(closed()),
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
                let reason =
                    exit::startup_output(error.as_ref()).unwrap_or_else(|| message.to_owned());
                self.report(status, Some(reason), None);
                return Err(ErrorData::internal_error(message, None));
            }
        };
        let published = lock(&client.standing)
            .connections
            .get(&self.key)
            .filter(|_| still_registered())
            .map(|(_, feed)| feed.publish(Some(Arc::clone(&connection))));
        match published {
            None => {
                connection.close().await;
                return Err(closed());
            }
            Some(Some(previous)) => {
                previous.close().await;
                if let Err(error) = verify().await {
                    client.withdraw(&self.key, &connection);
                    return Err(error);
                }
            }
            Some(None) => {}
        }
        if !still_registered() {
            client.withdraw(&self.key, &connection);
            return Err(closed());
        }
        *lock(&self.listing) = ToolPages::default();
        self.report(McpServerStatus::Connected, None, None);
        self.follow_process(&connection, registration);
        client.registration_changed(&self.key);
        client.prompt_watchers.notify(self.key.0);
        Ok(connection)
    }

    /// Let a concurrent open settle before attributing a completed agent call's
    /// failure. Only the transport used for that call can report the failure.
    pub(super) async fn report_call_failure(
        &self,
        connection: &Arc<McpServerConnection>,
        failure: &PollFailure,
    ) {
        let _opening = self.opening.lock().await;
        if self
            .standing
            .current()
            .is_some_and(|live| Arc::ptr_eq(&live, connection))
        {
            self.report_failure(failure);
        }
    }

    fn report_failure(&self, failure: &PollFailure) {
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
        self.report_failure(&error.poll_failure());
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
                let annotations = tool.annotations.as_ref();
                McpListedTool::bound(
                    tool.name.to_string(),
                    tool.title.as_deref(),
                    annotations.and_then(|hints| hints.title.as_deref()),
                    tool.description.as_deref(),
                    annotations.map_or_default(|hints| McpToolAnnotations {
                        read_only_hint: hints.read_only_hint,
                        destructive_hint: hints.destructive_hint,
                        open_world_hint: hints.open_world_hint,
                    }),
                )
            })
            .collect()
    }
}

impl FrontedConnection for ConfiguredServer {
    fn binding(&self) -> &McpServerBindingRef {
        &self.server.binding
    }

    fn matches(&self, server: &FrontedServer) -> bool {
        self.route.is_current()
            && self.server.binding == server.binding
            && self.server.launch_revision == server.launch_revision
            // A retained grant includes the resolved transport and sandbox policy,
            // excluding only the randomized name of that policy.
            && match self.server.adoption_receipt {
                Some(receipt) => server.adoption_receipt == Some(receipt),
                None => server.adoption_receipt.is_none() && self.server.reach == server.reach,
            }
            && self.server.in_process_caller == server.in_process_caller
            && self.server.lifetime == server.lifetime
            && self.server.live_overrides == server.live_overrides
            && self.server.provider_name == server.provider_name
            && self.server.enabled_tools == server.enabled_tools
            && self.server.disabled_tools == server.disabled_tools
    }

    fn retire(&self) {
        self.route.retired.store(true, Ordering::Release);
        self.services.client.registration_changed(&self.key);
        self.services.client.prompt_watchers.notify(self.key.0);
    }

    fn status(&self) -> McpServerStatusEmission {
        lock(&self.status).clone()
    }

    fn initialize(&self) -> BoxFuture<'_, Result<InitializeResult, ErrorData>> {
        async move {
            let connection = self.open(None, None, None).await?;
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
            let registration = self.route.registration(&self.server.binding)?;
            let connection = self.open(None, None, None).await?;
            self.check_reply(&connection, registration.as_ref())?;
            let cursor = if let ClientRequest::ListToolsRequest(page) = &request {
                page.params
                    .as_ref()
                    .and_then(|params| params.cursor.clone())
            } else {
                None
            };
            if cursor.is_some() {
                let listing = lock(&self.listing);
                if listing.registration != registration || listing.next != cursor {
                    return Err(closed());
                }
            }
            let result = connection
                .requests
                .send_request(request, RequestWait::Ordinary)
                .await;
            let _opening = self.opening.lock().await;
            self.route
                .check(&self.server.provider_name, &self.server.binding, None)
                .await?;
            self.check_reply(&connection, registration.as_ref())?;
            let mut result = result.map_err(|error| self.request_error(error))?;
            if let ServerResult::ListToolsResult(page) = &mut result {
                page.tools.retain(|tool| self.allows(&tool.name));
                let mut listing = lock(&self.listing);
                if cursor.is_none() {
                    *listing = ToolPages {
                        registration,
                        ..ToolPages::default()
                    };
                } else if cursor != listing.next || registration != listing.registration {
                    return Err(closed());
                }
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
            Ok(result)
        }
        .boxed()
    }

    fn call(
        self: Arc<Self>,
        caller: AgentToolCaller,
        tool_call_id: ToolCallId,
        request: CallToolRequestParams,
        progress: tokio::sync::watch::Sender<Option<rmcp::model::ProgressNotificationParam>>,
    ) -> BoxFuture<'static, AgentCallResult> {
        async move {
            if !caller.standing.is_current() {
                return Err(closed());
            }
            let registration = self.route.registration(&self.server.binding)?;
            let connection = self.open_for_tool(&request.name, None).await?;
            self.check_reply(&connection, registration.as_ref())?;
            if !caller.standing.is_current() {
                return Err(closed());
            }
            let mut status = self
                .services
                .call_status(self.key.0, caller.run_id, tool_call_id);
            status.opening_tool_name = caller.opening_tool_name;
            status.progress = Some(progress);
            AgentDispatch {
                dispatch: Arc::clone(&self.services.dispatch),
                client: Arc::clone(&self.services.client),
                standing: self.standing.clone(),
                status,
                server: Some((Arc::clone(&self), connection)),
            }
            .start(
                self.server.provider_name.as_str().to_owned(),
                registration,
                request,
                caller.standing,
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
