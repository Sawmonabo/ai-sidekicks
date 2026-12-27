//! Route a single tool call, report progress and distinguish explicit
//! withdrawal from a process loss that leaves the call resumable.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
    ProgressNotificationParam,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::agent_tools::{AgentToolRoute, AgentToolTarget};
use sidekicks_provider::driver::callback_tool::{
    CallbackExecution, CallbackToolInvocation, CallbackToolResult,
};
use sidekicks_provider::driver::native_helpers::{AGENT_MESSAGE, AGENT_RUN};
use sidekicks_provider::port::hook_tool_server::{HookToolAnswer, HookToolCall};
use sidekicks_provider::port::in_process_tool_servers::InProcessOpening;
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;
use tokio::time::{Instant, interval_at};
use tokio_util::sync::CancellationToken;

use super::{AdmittedRoute, AgentToolServer, no_such_tool, not_admitted};
use crate::tools::group::AgentTool;

/// How often a held call tells its caller it is still running, inside both providers' idle limits.
const PROGRESS_PERIOD: Duration = Duration::from_secs(45);

/// What a call is answered when its `_meta` names no run of its session.
const NO_CALLING_RUN: &str =
    "The daemon could not tell which run made this call, so the call was not run.";

/// What a denied or failed call is answered when the host gave no words of its own.
const NO_WORDS: &str = "The call was not run.";

// The approval owner can recognize withdrawal while the transport is
// still up. Share its decision with the task holding the answer.
struct Caller {
    withdrawal: CancellationToken,
    disconnected: CancellationToken,
    execution: CallbackExecution,
}

impl Caller {
    fn new(context: &RequestContext<RoleServer>, execution: CallbackExecution) -> Self {
        let (withdrawal, disconnected) = match context.extensions.get::<InProcessOpening>() {
            Some(opening) => (
                opening.withdrawal.child_token(),
                opening.disconnected.clone(),
            ),
            None => (CancellationToken::new(), context.ct.clone()),
        };
        Self {
            withdrawal,
            disconnected,
            execution,
        }
    }
}

impl AgentToolServer {
    /// Use the admitted route's own dispatcher and cancellation policy.
    pub(super) async fn dispatch_call(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let route = self.admitted(&context.extensions)?;
        if route.path.server_name == DAEMON_HOOKS_TOOL_SERVER_NAME {
            // A held hook call, such as a pause's, ends only by its answer or its caller's end.
            let lifetime = Caller::new(&context, CallbackExecution::Cancelable);
            let answer = Self::answer_hook_call(&route, request, &context);
            return Self::hold_call(&route, &context, &lifetime, answer).await;
        }
        if route.external.is_some() {
            let lifetime = Caller::new(&context, CallbackExecution::Cancelable);
            let answer = self.answer_call(&route, None, request, &context, &lifetime);
            return Self::hold_call(&route, &context, &lifetime, answer).await;
        }
        let groups = self.listed_groups(&route);
        let tool = groups
            .iter()
            .flat_map(|group| &group.tools)
            .find(|tool| tool.description.name == request.name)
            .copied();
        let lifetime = Caller::new(
            &context,
            tool.map_or(CallbackExecution::Cancelable, |tool| {
                tool.execution(&request)
            }),
        );
        let answer = self.answer_call(&route, tool, request, &context, &lifetime);
        Self::hold_call(&route, &context, &lifetime, answer).await
    }

    // Answers one call on `route`: its run, its arguments' check, then the entry's dispatcher.
    async fn answer_call(
        &self,
        route: &AdmittedRoute,
        tool: Option<AgentTool>,
        request: CallToolRequestParams,
        context: &RequestContext<RoleServer>,
        lifetime: &Caller,
    ) -> Result<CallToolResult, McpError> {
        let session_id = route.path.session_id;
        let browser_admission = tool.is_none().then(|| {
            route
                .entry
                .browser
                .as_ref()
                .and_then(|switch| switch.admission())
        });
        let driver = self
            .providers
            .lookup(route.entry.provider())
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        let calling_run = driver.calling_run(
            session_id,
            AgentToolRoute {
                target: match &route.external {
                    Some(server) => AgentToolTarget::Server(server.binding().clone()),
                    None if tool.is_some() => AgentToolTarget::Callback(request.name.to_string()),
                    None => AgentToolTarget::Page,
                },
                conversation: route.path.conversation,
                listener: route.entry.owner.clone(),
                opening: context
                    .extensions
                    .get::<InProcessOpening>()
                    .and_then(|opening| opening.binding.clone()),
            },
            context.meta.0.0.clone(),
        );
        let Some(caller) = context
            .ct
            .run_until_cancelled(calling_run)
            .await
            .ok_or_else(canceled)?
        else {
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
            let mut answer = Arc::clone(server).call(caller, tool_call_id, request, progress);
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
                                tracing::debug!(
                                    error = &error as &(dyn Error + 'static),
                                    "the caller did not receive tool progress"
                                );
                            }
                        }
                    }
                }
            }
        }
        let (browser, standing) = match tool {
            Some(_) => {
                let mut standing = caller.standing;
                if (lifetime.execution == CallbackExecution::Settle
                    || request.name.as_ref() == crate::tools::session::send::DESCRIPTION.name
                    || request.name.as_ref() == crate::tools::session::start::DESCRIPTION.name)
                    && let Some(native) = &caller.tool_call_id
                {
                    // A request number can repeat on a replacement MCP connection. Only the
                    // driver's own call id names the same effect across lost replies.
                    let mut hash = blake3::Hasher::new();
                    if matches!(request.name.as_ref(), AGENT_RUN | AGENT_MESSAGE) {
                        hash.update(b"sidekicks.bridge.send\0");
                    } else {
                        hash.update(b"sidekicks.callback\0");
                        hash.update(route.descriptor.id.as_bytes());
                        hash.update(b"\0");
                    }
                    hash.update(session_id.text().as_str().as_bytes());
                    hash.update(caller.run_id.text().as_str().as_bytes());
                    hash.update(native.as_str().as_bytes());
                    let mut bytes = [0; 16];
                    hash.finalize_xof().fill(&mut bytes);
                    let id = uuid::Builder::from_custom_bytes(bytes).into_uuid();
                    standing.native_request_key = Some(
                        ClientUuid::new(id.to_string()).expect("a custom UUID is a client key"),
                    );
                }
                let offered = self.session_tools;
                let browser = self.entries.browser.clone();
                let entry = Arc::downgrade(&route.entry);
                let descriptor = route.descriptor;
                let admitted = move |name: &str| {
                    entry.upgrade().is_some_and(|entry| {
                        entry.admits_callback(offered, browser.as_deref(), descriptor, name)
                    })
                };
                standing.can_message_agents = if let Some(scope) = &mut standing.bridge_scope {
                    let scope = Arc::make_mut(scope);
                    scope.restrict_callbacks(&route.entry.bridge.callbacks, admitted);
                    scope.allows_callback(AGENT_MESSAGE)
                } else {
                    admitted(AGENT_MESSAGE)
                };
                (None, standing)
            }
            None => {
                let (browser, standing) = context
                    .ct
                    .run_until_cancelled(self.resolve_browser_call(
                        route,
                        &request,
                        caller.standing,
                    ))
                    .await
                    .ok_or_else(canceled)??;
                if !standing.is_current() {
                    return Err(not_admitted());
                }
                route.check()?;
                (Some(browser), standing)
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
                let entry = Arc::downgrade(&route.entry);
                let server = route.path.server_name.clone();
                let mut standing = standing
                    .with_caller(
                        lifetime.withdrawal.clone(),
                        lifetime.disconnected.clone(),
                        lifetime.execution,
                    )
                    .requiring(move || {
                        entry
                            .upgrade()
                            .is_some_and(|entry| entry.is_current(&server))
                    });
                if let Some(enabled) = browser_admission {
                    let mut enabled = enabled.ok_or_else(not_admitted)?;
                    let original = enabled.clone();
                    standing = standing
                        .requiring(move || matches!(original.has_changed(), Ok(false)))
                        .until(async move {
                            let _ = enabled.changed().await;
                        });
                }
                (route.entry.dispatcher())(CallbackToolInvocation {
                    standing: Some(standing),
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
    // request carries a progress token. On process loss leave any held card
    // for restart. A caller withdrawal must first retire its pending card.
    async fn hold_call(
        route: &AdmittedRoute,
        context: &RequestContext<RoleServer>,
        lifetime: &Caller,
        answer: impl Future<Output = Result<CallToolResult, McpError>>,
    ) -> Result<CallToolResponse, McpError> {
        tokio::pin!(answer);
        let progress_token = context.meta.get_progress_token();
        let mut progress = interval_at(Instant::now() + PROGRESS_PERIOD, PROGRESS_PERIOD);
        let mut beats = 0_u32;
        let hosted =
            route.external.is_none() && route.path.server_name != DAEMON_HOOKS_TOOL_SERVER_NAME;
        let cancelable = lifetime.execution != CallbackExecution::Complete;
        let withdrawing = || hosted && lifetime.withdrawal.is_cancelled();
        loop {
            tokio::select! {
                biased;
                () = route.entry.ended(), if cancelable => {
                    if withdrawing() {
                        answer.await?;
                    }
                    return Err(McpError::internal_error("the caller's process is gone", None));
                }
                () = lifetime.withdrawal.cancelled(), if cancelable && !hosted => {
                    return Err(canceled());
                }
                () = lifetime.disconnected.cancelled(), if cancelable => {
                    // Transport loss drops the waiter for recovery. A native
                    // withdrawal reaches the original card even during teardown.
                    if withdrawing() {
                        answer.await?;
                    }
                    return Err(canceled());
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

fn canceled() -> McpError {
    McpError::internal_error("the caller canceled the call", None)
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
