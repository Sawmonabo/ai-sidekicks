//! The daemon's MCP server for its own agent tools, on rmcp. Every request reads its route afresh
//! from the HTTP request it came on: the session and tool server its path names, and the spawn
//! entry its secret admits, so a replaced spawn is never answered from a request's memory. A
//! listing shows each tool the way the spawn's provider loads it; a call is mapped to the run that
//! made it, checked against its tool's contract before any handler runs, held with progress, and
//! canceled when its caller goes away. On the daemon's hooks entry the spawn's driver lists the
//! tools its hook rows call and answers each call itself. A client of the revision without a
//! handshake hears a changed tool list on the `subscriptions/listen` request it holds open, as a
//! client of an older one hears it on its standing stream: every change since the spawn's entry
//! was made at the open, since such a client holds no listing mark, then each as it comes.

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http::header::AUTHORIZATION;
use http::request::Parts;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, DiscoverResult,
    Extensions, Implementation, InitializeRequestParams, InitializeResult, JsonObject,
    ListToolsResult, MetaObject, PaginatedRequestParams, ProgressNotificationParam,
    ServerCapabilities, SubscriptionFilter, Tool,
};
use rmcp::model::{
    ClientRequest, CompleteRequest, CompleteRequestParams, CompleteResult, GetPromptRequest,
    GetPromptRequestParams, GetPromptResponse, ListPromptsRequest, ListPromptsResult,
    ListResourceTemplatesRequest, ListResourceTemplatesResult, ListResourcesRequest,
    ListResourcesResult, ListToolsRequest, ReadResourceRequest, ReadResourceRequestParams,
    ReadResourceResponse, ServerResult,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::Value;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::callback_tools::host::CallbackToolHost;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::agent_tools::{
    AgentToolInstructions, AgentToolLoading, AgentToolRoute,
};
use sidekicks_provider::driver::callback_tool::{
    BrowserToolCall, CallbackToolInvocation, CallbackToolResult,
};
use sidekicks_provider::driver::native_helpers::{AGENT_RUN, WORKFLOW_TOOL};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::hook_tool_server::{HookToolAnswer, HookToolCall};
use sidekicks_provider::port::tool_server_route::{FrontedConnection, ToolServerConversation};
use sidekicks_provider::tool_server_name::{
    DAEMON_HOOKS_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAME,
};
use tokio::time::{Instant, interval_at};
use tokio_util::sync::CancellationToken;

use crate::tools::entries::{
    SentListingMark, StandingStreamEvent, ToolServerClient, ToolServerEntries, ToolServerEntry,
};
use crate::tools::group::{AgentTool, AgentToolGroup, ToolGroupLoading};
use crate::tools::session::rules::SHARED_RULES;

/// How often a held call tells its caller it is still running, inside both providers' idle limits.
const PROGRESS_PERIOD: Duration = Duration::from_secs(45);

/// The first segment of every tool server's path on the daemon's listener.
pub(crate) const TOOL_SERVER_PATH_ROOT: &str = "tools";

/// What a call is answered when its `_meta` names no run of its session.
const NO_CALLING_RUN: &str =
    "The daemon could not tell which run made this call, so the call was not run.";

/// What a denied or failed call is answered when the host gave no words of its own.
const NO_WORDS: &str = "The call was not run.";

/// Where a request reached the daemon's tool servers: the session, the conversation of it and the
/// tool server its path names, `/tools/<session id>/<conversation>/<server name>`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ToolServerPath {
    /// The session.
    pub session_id: SessionId,
    /// The conversation of the session whose spawn holds the route.
    pub conversation: ToolServerConversation,
    /// The tool server's name on the session's route.
    pub server_name: String,
}

/// The daemon's server for its own agent tools, one for every session and provider: it reads each
/// request's spawn entry, asks the spawn's driver which run made a call, and dispatches the call
/// through the entry's dispatcher, so the host's approval seam and activity records run on it.
/// A clone shares every part, one for each request the listener serves.
#[derive(Clone)]
pub struct AgentToolServer {
    /// Every live spawn's entry.
    entries: Arc<ToolServerEntries>,
    /// Each provider's driver and fixed facts.
    providers: Arc<ProviderRegistry>,
    /// Records a call whose arguments the received check refused.
    host: Arc<CallbackToolHost>,
    /// The session tools the daemon answers, in listing order: the only ones listed or called.
    session_tools: &'static [AgentTool],
}

// A request's route: where it came and the spawn entry its secret admits there.
struct AdmittedRoute {
    external: Option<Arc<dyn FrontedConnection>>,
    path: ToolServerPath,
    entry: Arc<ToolServerEntry>,
    descriptor: &'static ProviderDescriptor,
}

impl AdmittedRoute {
    fn check(&self) -> Result<(), McpError> {
        if self.entry.is_current(&self.path.server_name) {
            Ok(())
        } else {
            Err(not_admitted())
        }
    }
}

impl ToolServerPath {
    /// Reads a request's path; `None` for a path naming no session, conversation and tool server.
    pub fn parse(path: &str) -> Option<Self> {
        let mut segments = path.strip_prefix('/')?.split('/');
        let (
            Some(TOOL_SERVER_PATH_ROOT),
            Some(session),
            Some(conversation),
            Some(server_name),
            None,
        ) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        )
        else {
            return None;
        };
        Some(Self {
            session_id: SessionId::new(session).ok()?,
            conversation: conversation.parse().ok()?,
            server_name: (!server_name.is_empty()).then(|| server_name.to_owned())?,
        })
    }
}

impl fmt::Display for ToolServerPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "/{TOOL_SERVER_PATH_ROOT}/{}/{}/{}",
            self.session_id, self.conversation, self.server_name
        )
    }
}

impl AgentToolServer {
    /// A server over `entries` offering `session_tools`, the session tools the daemon answers,
    /// reading each spawn's provider from `providers` and recording refused arguments through
    /// `host`.
    pub fn new(
        entries: Arc<ToolServerEntries>,
        providers: Arc<ProviderRegistry>,
        host: Arc<CallbackToolHost>,
        session_tools: &'static [AgentTool],
    ) -> Self {
        Self {
            entries,
            providers,
            host,
            session_tools,
        }
    }

    // The route of the request whose `extensions` hold its HTTP parts. Fails for a request with no
    // parts, a path naming no tool server, a secret no live entry admits, or a provider no driver
    // answers.
    fn admitted(&self, extensions: &Extensions) -> Result<AdmittedRoute, McpError> {
        let (path, authorization) = request_route(extensions)?;
        let (entry, external) = self
            .entries
            .admitted_client(&path, authorization)
            .ok_or_else(not_admitted)?
            .into_route();
        let descriptor = self
            .providers
            .descriptor(entry.provider())
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        Ok(AdmittedRoute {
            external,
            path,
            entry,
            descriptor,
        })
    }

    // The groups the route's spawn lists on the tool server its path names: every group for a
    // provider that marks what it loads up front, and only the up-front groups on the daemon's
    // own entry, the deferred ones on any other, for a provider that defers whole entries.
    fn listed_groups(&self, route: &AdmittedRoute) -> Vec<AgentToolGroup> {
        let mut group = AgentToolGroup::session(self.session_tools, Some(route.descriptor));
        let listing = &route.entry.bridge;
        group.tools.retain(|tool| {
            listing
                .callbacks
                .iter()
                .any(|name| name == tool.description.name)
        });
        if listing.workflow.is_some() {
            group.tools.push(super::bridge::ATTACHED_TOOL);
        }
        let groups = group.split_by_loading();
        match route.descriptor.agent_tool_loading {
            AgentToolLoading::MarkedOnListing { .. } => groups.into(),
            AgentToolLoading::EntryPerLoading => {
                let loading = if route.path.server_name == DAEMON_TOOL_SERVER_NAME {
                    ToolGroupLoading::UpFront
                } else {
                    ToolGroupLoading::Deferred
                };
                groups
                    .into_iter()
                    .filter(|group| group.loading == loading)
                    .collect()
            }
        }
    }

    // The client of a spawn's server the request whose `extensions` hold its HTTP parts presents.
    // Fails as `admitted` does.
    fn admitted_client(&self, extensions: &Extensions) -> Result<ToolServerClient, McpError> {
        let (path, authorization) = request_route(extensions)?;
        self.entries
            .admitted_client(&path, authorization)
            .ok_or_else(not_admitted)
    }

    // What the server answers on connection for `route`, the shared rules among it for a provider
    // that takes them there; the hooks entry takes none, since only hook rows call its tools.
    async fn info_for(&self, route: &AdmittedRoute) -> Result<InitializeResult, McpError> {
        if let Some(server) = &route.external {
            let info = server.initialize().await?;
            route.check()?;
            return Ok(info);
        }
        let info = self.get_info();
        if route.path.server_name == DAEMON_HOOKS_TOOL_SERVER_NAME {
            return Ok(info);
        }
        Ok(match route.descriptor.agent_tool_instructions {
            AgentToolInstructions::OnConnection => info.with_instructions(SHARED_RULES),
            AgentToolInstructions::OnConversation => info,
        })
    }

    async fn read_external(
        &self,
        context: RequestContext<RoleServer>,
        request: ClientRequest,
    ) -> Result<ServerResult, McpError> {
        let route = self.admitted(&context.extensions)?;
        let Some(server) = &route.external else {
            return Err(McpError::invalid_request(
                "Not a configured tool server",
                None,
            ));
        };
        tokio::select! {
            answer = server.read(request) => {
                route.check()?;
                answer
            },
            () = context.ct.cancelled() => Err(McpError::internal_error("The read was canceled", None)),
            () = route.entry.ended() => Err(not_admitted()),
        }
    }

    // The route's tools as its provider loads them, each up-front tool marked where the provider
    // reads a mark.
    async fn answer_list_tools(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let route = self.admitted(&context.extensions)?;
        if route.path.server_name == DAEMON_HOOKS_TOOL_SERVER_NAME {
            let tools = route
                .entry
                .hook_tools()
                .map_or(&[][..], |hooks| hooks.tools());
            return Ok(ListToolsResult::with_all_items(
                tools
                    .iter()
                    .map(|tool| {
                        // The row's template fills the arguments, so any object is taken.
                        let schema =
                            JsonObject::from_iter([("type".to_owned(), Value::from("object"))]);
                        Tool::new(tool.name, tool.description, Arc::new(schema))
                    })
                    .collect(),
            ));
        }
        let mark = match route.descriptor.agent_tool_loading {
            AgentToolLoading::MarkedOnListing { meta_key } => Some(meta_key),
            AgentToolLoading::EntryPerLoading => None,
        };
        let mut tools = Vec::new();
        for group in self.listed_groups(&route) {
            for tool in &group.tools {
                let listed = if tool.description.name == WORKFLOW_TOOL
                    && let Some(attached) = &route.entry.bridge.workflow
                {
                    Tool::new(
                        attached.name.clone(),
                        attached.description.clone(),
                        Arc::new(attached.input_schema.clone()),
                    )
                } else {
                    list_tool(tool, route.entry.bridge.agents.as_deref())
                };
                tools.push(match mark {
                    Some(meta_key) if group.loading == ToolGroupLoading::UpFront => listed
                        .with_meta(MetaObject(JsonObject::from_iter([(
                            meta_key.to_owned(),
                            Value::Bool(true),
                        )]))),
                    Some(_) | None => listed,
                });
            }
        }
        tools.extend(self.browser_tools(&route).await?);
        route.check()?;
        Ok(ListToolsResult::with_all_items(tools))
    }

    // Resolve names at both listing and call time. A page cannot shadow a daemon callback
    // or advertise a tool on an entry that should never receive it.
    fn browser_group(&self, route: &AdmittedRoute) -> Option<&dyn super::group::BrowserTools> {
        route
            .entry
            .browser
            .as_ref()
            .filter(|switch| switch.is_enabled())?;
        self.entries.browser.as_deref()
    }

    fn browser_call(
        &self,
        route: &AdmittedRoute,
        name: &str,
        group: &dyn super::group::BrowserTools,
    ) -> Option<BrowserToolCall> {
        if name == WORKFLOW_TOOL
            || self
                .session_tools
                .iter()
                .chain(&super::tasks::TOOLS)
                .any(|held| held.description.name == name)
        {
            return None;
        }
        if route.descriptor.agent_tool_loading == AgentToolLoading::EntryPerLoading
            && (route.path.server_name == DAEMON_TOOL_SERVER_NAME)
                != (group.loading(name) == ToolGroupLoading::UpFront)
        {
            return None;
        }
        let listing = &route.entry.bridge;
        if group.builtins().iter().any(|tool| tool.name == name) {
            listing
                .callbacks
                .iter()
                .any(|callback| callback == name)
                .then_some(BrowserToolCall::Builtin(
                    route.descriptor.agent_tool_changes,
                ))
        } else {
            listing.allows_page_tools.then_some(BrowserToolCall::Page)
        }
    }

    async fn browser_tools(&self, route: &AdmittedRoute) -> Result<Vec<Tool>, McpError> {
        let Some(group) = self.browser_group(route) else {
            return Ok(Vec::new());
        };
        let mut listing = group
            .list(route.path.session_id, route.descriptor.agent_tool_changes)
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        listing.retain(|tool| self.browser_call(route, &tool.name, group).is_some());
        Ok(listing)
    }

    async fn resolve_browser_call(
        &self,
        route: &AdmittedRoute,
        name: &str,
    ) -> Result<BrowserToolCall, McpError> {
        let group = self
            .browser_group(route)
            .ok_or_else(|| no_such_tool(name))?;
        let call = self
            .browser_call(route, name, group)
            .ok_or_else(|| no_such_tool(name))?;
        group
            .has_tool(
                route.path.session_id,
                route.descriptor.agent_tool_changes,
                name,
            )
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?
            .then_some(call)
            .ok_or_else(|| no_such_tool(name))
    }

    // Answers one call on `route`: its run, its arguments' check, then the entry's dispatcher.
    async fn answer_call(
        &self,
        route: &AdmittedRoute,
        tool: Option<AgentTool>,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let session_id = route.path.session_id;
        let driver = self
            .providers
            .lookup(route.entry.provider())
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        let calling_run = || {
            driver.calling_run(
                session_id,
                AgentToolRoute {
                    conversation: route.path.conversation,
                    listener: route.entry.owner.clone(),
                    opening: context.extensions.get().cloned(),
                },
                context.meta.0.0.clone(),
            )
        };
        let Some(caller) = calling_run().await else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                NO_CALLING_RUN,
            )]));
        };
        route.check()?;
        let tool_call_id = match caller.tool_call_id.clone() {
            Some(tool_call_id) => tool_call_id,
            None => ToolCallId::new(context.id.to_string()).map_err(|error| {
                McpError::invalid_params(
                    format!("the call's request id is no call id: {error}"),
                    None,
                )
            })?,
        };
        if let Some(server) = &route.external {
            let (progress, mut latest) = tokio::sync::watch::channel(None);
            let mut answer =
                Arc::clone(server).call(caller.run_id, tool_call_id, request, progress);
            let Some(token) = context.meta.get_progress_token() else {
                return answer.await;
            };
            loop {
                tokio::select! {
                    biased;
                    result = &mut answer => return result,
                    changed = latest.changed() => {
                        if changed.is_err() {
                            return answer.await;
                        }
                        let notice = latest.borrow_and_update().clone();
                        if let Some(mut notice) = notice {
                            notice.progress_token = token.clone();
                            if let Err(error) = context.peer.notify_progress(notice).await {
                                tracing::debug!(%error, "the caller did not receive tool progress");
                            }
                        }
                    }
                }
            }
        }
        let browser = match tool {
            Some(_) => None,
            None => {
                let browser = self.resolve_browser_call(route, &request.name).await?;
                if calling_run().await.as_ref() != Some(&caller) {
                    return Err(not_admitted());
                }
                route.check()?;
                Some(browser)
            }
        };
        let tool_name = FreeFormText::new(request.name.to_string())
            .map_err(|error| McpError::invalid_params(error.to_string(), None))?;
        let arguments = request.arguments.unwrap_or_default();
        let fault = match tool {
            Some(tool) => (tool.received_fault)(&arguments).map_err(|error| {
                McpError::internal_error(format!("the tool's check does not build: {error}"), None)
            })?,
            // The browser checks the arguments against the current page's own schema.
            None => None,
        };
        let result = match fault {
            Some(fault) => {
                self.host
                    .refuse_invalid_arguments(
                        session_id,
                        caller.run_id,
                        tool_name,
                        tool_call_id,
                        &fault,
                    )
                    .await
            }
            None => {
                (route.entry.dispatcher())(CallbackToolInvocation {
                    terminal: None,
                    browser,
                    tool_name,
                    arguments,
                    tool_call_id,
                    session_id,
                    run_id: caller.run_id,
                })
                .await
            }
        };
        Ok(compose_call_result(result))
    }

    // Answers one call a hook row made on the hooks entry, through the tools the spawn's driver
    // gave it; the call's token is canceled once the call is abandoned, however it ends.
    async fn answer_hook_call(
        route: &AdmittedRoute,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let Some(hooks) = route.entry.hook_tools() else {
            return Err(no_such_tool(&request.name));
        };
        let token = CancellationToken::new();
        let _canceled_when_abandoned = token.clone().drop_guard();
        let call = HookToolCall {
            tool_name: request.name.to_string(),
            arguments: request.arguments.unwrap_or_default(),
            meta: context.meta.0.0.clone(),
        };
        match hooks.answer(call, &token).await {
            HookToolAnswer::Answered(text) => {
                Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
            }
            HookToolAnswer::Canceled => {
                Err(McpError::internal_error("the hook call was canceled", None))
            }
            HookToolAnswer::NoSuchTool => Err(no_such_tool(&request.name)),
        }
    }

    // Holds `answer` until it settles, telling the caller every 45 s it still runs where the
    // request carries a progress token; a cancelable call ends early once its caller canceled it
    // or dropped the stream it is answered on, which rmcp cancels the call's token for, or its
    // spawn's process is gone, dropping the answer's work.
    async fn hold_call(
        route: &AdmittedRoute,
        context: &RequestContext<RoleServer>,
        is_cancelable: bool,
        answer: impl Future<Output = Result<CallToolResult, McpError>>,
    ) -> Result<CallToolResponse, McpError> {
        tokio::pin!(answer);
        let progress_token = context.meta.get_progress_token();
        let mut progress = interval_at(Instant::now() + PROGRESS_PERIOD, PROGRESS_PERIOD);
        let mut beats = 0_u32;
        loop {
            tokio::select! {
                biased;
                // Either ending drops the answer's future, and with it the handler's work.
                () = context.ct.cancelled(), if is_cancelable => {
                    return Err(McpError::internal_error("the caller canceled the call", None));
                }
                () = route.entry.ended(), if is_cancelable => {
                    return Err(McpError::internal_error("the caller's process is gone", None));
                }
                answer = &mut answer => return answer.map(CallToolResponse::from),
                _ = progress.tick(), if progress_token.is_some() => {
                    beats += 1;
                    let token = progress_token.clone().expect("the arm runs only with a token");
                    let beat = ProgressNotificationParam::new(token, f64::from(beats));
                    // A beat that cannot be sent leaves the call running: the stream's own close
                    // ends a cancelable call, and any other runs to its answer.
                    if let Err(error) = context.peer.notify_progress(beat).await {
                        tracing::debug!(
                            error = &error as &(dyn Error + 'static),
                            "a held call's progress did not reach its caller"
                        );
                    }
                }
            }
        }
    }
}

impl ServerHandler for AgentToolServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
        .with_server_info(Implementation::new(
            DAEMON_TOOL_SERVER_NAME,
            env!("CARGO_PKG_VERSION"),
        ))
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        let route = self.admitted(&context.extensions)?;
        let negotiated = self.negotiate_initialize(&request)?;
        context.peer.set_peer_info(request);
        Ok(self
            .info_for(&route)
            .await?
            .with_protocol_version(negotiated.protocol_version))
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, McpError> {
        let route = self.admitted(&context.extensions)?;
        Ok(DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.info_for(&route).await?,
        ))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let route = self.admitted(&context.extensions)?;
        if let Some(server) = &route.external {
            let request = ClientRequest::ListToolsRequest(ListToolsRequest::with_param(
                request.unwrap_or_default(),
            ));
            let ServerResult::ListToolsResult(tools) = server.read(request).await? else {
                return Err(unexpected_result());
            };
            route.check()?;
            return Ok(tools);
        }
        self.answer_list_tools(&context).await
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        let request = ClientRequest::ListPromptsRequest(ListPromptsRequest::with_param(
            request.unwrap_or_default(),
        ));
        let ServerResult::ListPromptsResult(prompts) = self.read_external(context, request).await?
        else {
            return Err(unexpected_result());
        };
        Ok(prompts)
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let request = ClientRequest::ListResourcesRequest(ListResourcesRequest::with_param(
            request.unwrap_or_default(),
        ));
        let ServerResult::ListResourcesResult(resources) =
            self.read_external(context, request).await?
        else {
            return Err(unexpected_result());
        };
        Ok(resources)
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let request = ClientRequest::ListResourceTemplatesRequest(
            ListResourceTemplatesRequest::with_param(request.unwrap_or_default()),
        );
        let ServerResult::ListResourceTemplatesResult(templates) =
            self.read_external(context, request).await?
        else {
            return Err(unexpected_result());
        };
        Ok(templates)
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, McpError> {
        let request = ClientRequest::CompleteRequest(CompleteRequest::new(request));
        let ServerResult::CompleteResult(result) = self.read_external(context, request).await?
        else {
            return Err(unexpected_result());
        };
        Ok(result)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        let request = ClientRequest::GetPromptRequest(GetPromptRequest::new(request));
        let result = self.read_external(context, request).await?;
        if let ServerResult::GetPromptResult(result) = result {
            return Ok(result.into());
        }
        if let ServerResult::InputRequiredResult(input) = result {
            return Ok(input.into());
        }
        Err(unexpected_result())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let request = ClientRequest::ReadResourceRequest(ReadResourceRequest::new(request));
        let result = self.read_external(context, request).await?;
        if let ServerResult::ReadResourceResult(result) = result {
            return Ok(result.into());
        }
        if let ServerResult::InputRequiredResult(input) = result {
            return Ok(input.into());
        }
        Err(unexpected_result())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let route = self.admitted(&context.extensions)?;
        if route.path.server_name == DAEMON_HOOKS_TOOL_SERVER_NAME {
            // A held hook call, such as a pause's, ends only by its answer or its caller's end.
            let answer = Self::answer_hook_call(&route, request, &context);
            return Self::hold_call(&route, &context, true, answer).await;
        }
        if route.external.is_some() {
            let answer = self.answer_call(&route, None, request, &context);
            return Self::hold_call(&route, &context, true, answer).await;
        }
        let groups = self.listed_groups(&route);
        let (tool, is_cancelable) = groups
            .iter()
            .find_map(|group| {
                let tool = group
                    .tools
                    .iter()
                    .find(|tool| tool.description.name == request.name)?;
                Some((Some(*tool), group.can_cancel(tool.description.name)))
            })
            .unwrap_or((None, true));
        let answer = self.answer_call(&route, tool, request, &context);
        Self::hold_call(&route, &context, is_cancelable, answer).await
    }

    fn accepted_subscription_filter(
        &self,
        _requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        // rmcp narrows what this accepts to what the client requested before it acknowledges.
        Some(SubscriptionFilter::builder().tools_list_changed().build())
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        let client = self.admitted_client(&context.request_context().extensions)?;
        let mut marks = client.open_standing_stream(SentListingMark::Absent);
        loop {
            let event = tokio::select! {
                () = context.cancelled() => return Ok(()),
                event = client.next_standing_event(&mut marks) => event,
            };
            match event {
                StandingStreamEvent::ToolsChanged => context
                    .sink()
                    .notify_tool_list_changed()
                    .await
                    .map_err(|error| McpError::internal_error(error.to_string(), None))?,
                StandingStreamEvent::Closed => return Ok(()),
            }
        }
    }
}

// The tool server the path of the HTTP parts the request whose `extensions` hold them names, and
// their `Authorization` header. Fails for a request with no parts or a path naming no tool server.
fn request_route(extensions: &Extensions) -> Result<(ToolServerPath, Option<&[u8]>), McpError> {
    let parts = extensions
        .get::<Parts>()
        .ok_or_else(|| McpError::invalid_request("the request came on no tool route", None))?;
    let path = ToolServerPath::parse(parts.uri.path()).ok_or_else(|| {
        McpError::invalid_request("the request's path names no tool server", None)
    })?;
    let authorization = parts
        .headers
        .get(AUTHORIZATION)
        .map(http::HeaderValue::as_bytes);
    Ok((path, authorization))
}

// The refusal of a request whose secret no live spawn admits.
fn not_admitted() -> McpError {
    McpError::invalid_request("the request's secret admits no live spawn", None)
}

fn unexpected_result() -> McpError {
    McpError::internal_error("The server answered a different request", None)
}

// The refusal of a call naming a tool the entry does not offer.
fn no_such_tool(name: &str) -> McpError {
    McpError::invalid_params(format!("the session offers no tool named {name}"), None)
}

// `tool` as a listing shows it, from its declared description and its arguments' schema.
fn list_tool(tool: &AgentTool, agents: Option<&str>) -> Tool {
    let SessionCallbackTool {
        name,
        description,
        mut input_schema,
    } = tool.callback_tool();
    if name == AGENT_RUN
        && let Some(agents) = agents
    {
        let description = &mut input_schema
            .get_mut("properties")
            .expect("agent_run has fields")["agent"]["description"];
        let summary = description
            .as_str()
            .expect("agent_run describes its agent field");
        *description = Value::String(format!("{summary}\n\n{agents}"));
    }
    Tool::new(name, description, Arc::new(input_schema))
}

// The host's answer as the provider reads it: a completed call's output as text, and a denied or
// failed one as an error result carrying its words, which the model reads.
fn compose_call_result(result: CallbackToolResult) -> CallToolResult {
    match result {
        CallbackToolResult::Mcp(reply) => *reply,
        CallbackToolResult::Completed { output, .. } => {
            CallToolResult::success(output.map_or_else(Vec::new, |output| {
                let text = output
                    .as_str()
                    .map_or_else(|| output.to_string(), str::to_owned);
                vec![ContentBlock::text(text)]
            }))
        }
        CallbackToolResult::Denied { error } | CallbackToolResult::Failed { error } => {
            CallToolResult::error(vec![ContentBlock::text(
                error.unwrap_or_else(|| NO_WORDS.to_owned()),
            )])
        }
    }
}
#[cfg(test)]
pub(in crate::tools) mod tests;
