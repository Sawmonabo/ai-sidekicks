//! A call either returns its result inline or hands its single running future to the daemon.
//! Results reach the caller through the session's message queue or its helper's own hooks.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tools::{TaskOutputArguments, TaskStopArguments};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_mcp::client::dispatch::agent::{
    AgentCall, AgentCallReceipt, AgentCallResult, AgentCalls,
};
use sidekicks_provider::callback_tools::tasks::{
    BackgroundCall, BackgroundCalls, BackgroundResult, BackgroundStart,
};
use sidekicks_provider::driver::agent_tools::AgentToolLongCall;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_messages::SessionMessageKind;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunStateReader, read_run_provider};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

use super::AgentToolError;
use crate::orchestration::session_messages::SessionMessageService;

mod history;

const HOLD: Duration = Duration::from_secs(120);
const MAX_WAIT_SECONDS: f64 = 10.0;
type ToolResult<T = String> = Result<T, AgentToolError>;

/// The shared calls of the daemon's tool server and the servers it fronts.
#[derive(Clone)]
pub(crate) struct BackgroundTasks {
    calls: Arc<BackgroundCalls>,
    dispatch: Arc<PortRegistration<Arc<dyn InboundDispatch>>>,
    messages: Arc<SessionMessageService>,
}

struct Caller {
    terminal: Option<ProviderId>,
    helper: bool,
    handles: bool,
}

impl BackgroundTasks {
    /// Uses the drivers' table so their transcript and helper hooks see the same tasks.
    pub(crate) fn new(ports: &DriverPorts, messages: Arc<SessionMessageService>) -> Self {
        Self {
            calls: Arc::clone(&ports.background_tasks),
            dispatch: Arc::clone(&ports.inbound_dispatch),
            messages,
        }
    }

    /// Runs a question on a single copy. Dropping its future stops that copy in its driver.
    pub(super) async fn hold_ask(
        &self,
        call: &CallbackToolInvocation,
        target: SessionId,
        name: String,
        ask: impl Future<Output = ToolResult> + Send + 'static,
    ) -> ToolResult {
        let caller = self
            .caller(
                call.session_id,
                call.run_id,
                call.terminal
                    .as_ref()
                    .map(|terminal| terminal.provider.clone()),
            )
            .await?;
        if !caller.handles {
            return ask.await;
        }
        let request = BackgroundStart {
            id: mint_uuid_v7().to_string(),
            survives_restart: false,
            session_id: call.session_id,
            run_id: call.run_id,
            tool_call_id: call.tool_call_id.clone(),
            server: DAEMON_TOOL_SERVER_NAME.to_owned(),
            tool: call.tool_name.as_str().to_owned(),
            stop: CancellationToken::new(),
        };
        match self
            .hold_call(
                request,
                caller,
                (target, name),
                ask,
                move |answer| match answer {
                    Ok(body) => BackgroundResult::Completed(body),
                    Err(AgentToolError::Refused(words)) => BackgroundResult::Failed(words),
                    Err(AgentToolError::Failed(error)) => {
                        tracing::error!(
                            error = error.as_ref() as &(dyn Error + 'static),
                            "a background question failed"
                        );
                        BackgroundResult::Failed(
                            "The copy could not answer the question.".to_owned(),
                        )
                    }
                },
                None,
            )
            .await
        {
            Ok(answer) => answer,
            Err(handle) => Ok(handle),
        }
    }

    // The driver's own run is authoritative. A helper can run on another provider than its lead.
    async fn caller(
        &self,
        session: SessionId,
        run: RunId,
        terminal: Option<ProviderId>,
    ) -> ToolResult<Caller> {
        let directory = &self.messages.directory;
        let (provider, helper) = if let Some(provider) = &terminal {
            (provider.clone(), false)
        } else {
            directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    let parent = RunStateReader::new(reader)
                        .read_run_parentage(&run)?
                        .filter(|parent| parent.session_id == session);
                    let Some((parent, binding)) = parent.zip(read_run_provider(reader, &run)?)
                    else {
                        return Err(AgentToolError::Refused("The calling run ended.".to_owned()));
                    };
                    Ok((
                        binding.provider,
                        parent.reached_by == Some(ChildRunProvenance::ProviderSubagent),
                    ))
                })
                .await?
        };
        let descriptor = directory
            .providers
            .descriptor(&provider)
            .map_err(AgentToolError::failed)?;
        Ok(Caller {
            terminal,
            helper,
            handles: descriptor.agent_tool_long_call == AgentToolLongCall::DaemonHandle,
        })
    }

    // The outer result distinguishes the original response from a handle. A server gets its own
    // cancellation request and keeps being followed if it refuses. A local copy stops on drop.
    async fn hold_call<T: Send + 'static>(
        &self,
        mut call: BackgroundStart,
        caller: Caller,
        origin: (SessionId, String),
        work: impl Future<Output = T> + Send + 'static,
        finish: impl FnOnce(T) -> BackgroundResult + Send + 'static,
        receipt: Option<AgentCallReceipt>,
    ) -> Result<T, String> {
        let started = Instant::now();
        let mut work = Box::pin(work);
        tokio::select! {
            biased;
            result = &mut work => return Ok(result),
            () = self.messages.incoming(call.session_id) => {},
            () = sleep_until(started + HOLD) => {},
        }
        if let Some(receipt) = &receipt {
            if let Err(error) = receipt.background().await {
                tracing::error!(%error, "could not record the task, keeping its call in the foreground");
                return Ok(work.await);
            }
            call.survives_restart = receipt.can_resume();
        }
        let seconds = started.elapsed().as_secs();
        let tool = call.tool.clone();
        let task = self
            .calls
            .start(call, caller.terminal, started, caller.helper);
        let id = &task.id;
        let handle = format!(
            "Tool \"{tool}\" is still running after {seconds}s. It was moved to the background as \
             task {id} and keeps running; you'll receive a notification with the result when it \
             completes. You can keep working in the meantime. To stop it, call task_stop with \
             task_id \"{id}\"."
        );
        let tasks = self.clone();
        tokio::spawn(async move {
            let outcome = tokio::select! {
                biased;
                () = tasks.messages.stop.cancelled() =>
                    BackgroundResult::Stopped(ToolCallEndCause::DaemonStop),
                () = task.stop.cancelled(), if receipt.is_none() =>
                    BackgroundResult::Stopped(ToolCallEndCause::Stopped),
                result = &mut work => finish(result),
            };
            drop(work);
            let outcome = task.finish(outcome);
            if caller.helper {
                if receipt.is_none() {
                    return;
                }
                tokio::select! {
                    () = task.notification_taken.cancelled() => {},
                    () = tasks.messages.stop.cancelled() => return,
                }
            } else {
                let body = outcome.text(&task.id, &task.label);
                let delivered = !tasks.messages.stop.is_cancelled()
                    && tasks.notify(task.session_id, origin, &task.id, body).await;
                tasks.calls.delivered(&task.id);
                if !delivered {
                    return;
                }
            }
            if let Some(receipt) = receipt {
                record_delivery(&receipt).await;
            }
        });
        Err(handle)
    }

    async fn notify(
        &self,
        session: SessionId,
        origin: (SessionId, String),
        id: &str,
        body: String,
    ) -> bool {
        let item = QueueItemId::new(id).expect("each task has its own minted UUID");
        match self
            .messages
            .arrive(
                session,
                origin.0,
                origin.1,
                SessionMessageKind::Answer { body },
                item,
            )
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(error = &error as &(dyn Error + 'static), session_id = %session,
                    task_id = id, "a background call could not notify its session");
                false
            }
        }
    }

    /// Returns the latest status, optionally waiting for the result for at most ten seconds.
    pub(super) async fn output(
        &self,
        call: &CallbackToolInvocation,
        request: TaskOutputArguments,
    ) -> ToolResult {
        let id = request.task_id.as_str();
        let Some(task) = self.owned(call, id).await? else {
            return self.stored_output(call, id).await;
        };
        let wait = request
            .wait_seconds
            .map_or(0.0, |seconds| seconds.get().min(MAX_WAIT_SECONDS));
        if let Ok(outcome) = timeout(Duration::from_secs_f64(wait), task.wait()).await {
            return Ok(outcome.text(&task.id, &task.label));
        }
        Ok(format!("MCP task {id} ({}) is running.", task.label))
    }

    /// Asks only the caller's own task to stop.
    pub(super) async fn stop(
        &self,
        call: &CallbackToolInvocation,
        request: TaskStopArguments,
    ) -> ToolResult {
        let id = request.task_id.as_str();
        let Some(task) = self.owned(call, id).await? else {
            return self.stored_output(call, id).await;
        };
        if let Some(outcome) = task.result() {
            return Ok(outcome.text(&task.id, &task.label));
        }
        task.stop.cancel();
        Ok(format!(
            "Requested a stop for MCP task {id} ({}).",
            task.label
        ))
    }

    async fn owned(
        &self,
        call: &CallbackToolInvocation,
        id: &str,
    ) -> ToolResult<Option<Arc<BackgroundCall>>> {
        let Some(task) = self.calls.find(call.session_id, id) else {
            return Ok(None);
        };
        if call.terminal.as_ref().map(|caller| &caller.provider) != task.terminal.as_ref() {
            return Err(unknown(id));
        }
        if task.terminal.is_none() && call.run_id != task.run_id {
            let (session, current, original) = (call.session_id, call.run_id, task.run_id);
            let same = self
                .messages
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    same_agent(reader, session, current, original)
                })
                .await?;
            if !same {
                return Err(unknown(id));
            }
        }
        Ok(Some(task))
    }
}

fn same_agent(
    reader: &rusqlite::Connection,
    session: SessionId,
    current: RunId,
    original: RunId,
) -> ToolResult<bool> {
    let agents = RunAgentReader::new(reader);
    Ok(agents
        .read_agent(&session, &current)
        .map_err(AgentToolError::failed)?
        == agents
            .read_agent(&session, &original)
            .map_err(AgentToolError::failed)?)
}

fn unknown(id: &str) -> AgentToolError {
    AgentToolError::Refused(format!("No MCP task {id} belongs to this conversation."))
}

fn mcp_result(result: AgentCallResult) -> BackgroundResult {
    match result {
        Ok(reply) => {
            let body = serde_json::to_string(&reply).expect("a tool result serializes as JSON");
            if reply.is_error == Some(true) {
                BackgroundResult::Failed(body)
            } else {
                BackgroundResult::Completed(body)
            }
        }
        Err(error) if error.code.0 == -32800 => {
            BackgroundResult::Stopped(ToolCallEndCause::Stopped)
        }
        Err(error) => BackgroundResult::Failed(error.message.into_owned()),
    }
}

async fn record_delivery(receipt: &AgentCallReceipt) {
    if let Err(error) = receipt.delivered().await {
        tracing::error!(%error, task_id = receipt.command_id(), "could not record task delivery");
    }
}

impl AgentCalls for BackgroundTasks {
    fn hold(&self, call: AgentCall) -> BoxFuture<'_, AgentCallResult> {
        async move {
            let caller = self
                .caller(call.session_id, call.run_id, None)
                .await
                .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            let receipt = call.receipt;
            let origin = (call.session_id, receipt.server_name().to_owned());
            let start = BackgroundStart {
                id: receipt.command_id().to_owned(),
                session_id: call.session_id,
                run_id: call.run_id,
                tool_call_id: call.tool_call_id,
                server: receipt.server_name().to_owned(),
                tool: receipt.tool_name().to_owned(),
                stop: call.stop,
                survives_restart: false,
            };
            let result = if caller.handles {
                self.hold_call(
                    start,
                    caller,
                    origin,
                    call.work,
                    mcp_result,
                    Some(receipt.clone()),
                )
                .await
            } else {
                Ok(call.work.await)
            };
            match result {
                Ok(result) => {
                    receipt.complete().await?;
                    result
                }
                Err(handle) => Ok(CallToolResult::success(vec![ContentBlock::text(handle)])),
            }
        }
        .boxed()
    }

    fn resume(&self, call: AgentCall) -> BoxFuture<'_, ()> {
        self.resume_mcp(call).boxed()
    }
}
