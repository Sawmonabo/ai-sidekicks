//! A call either returns its result inline or hands its single running future to the daemon.
//! Results reach the caller through the session's message queue or a child agent's own hooks.

use std::error::Error;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use lru::LruCache;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use sidekicks_agent::tools::session::ask::SessionAskResult;
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tools::{TaskOutputArguments, TaskStopArguments};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_mcp::client::dispatch::agent::{
    AgentCall, AgentCallReceipt, AgentCallResult, AgentCalls,
};
use sidekicks_provider::callback_tools::tasks::{
    BackgroundCall, BackgroundCalls, BackgroundResult, BackgroundStart, RecordStop,
};
use sidekicks_provider::driver::agent_tools::{AgentToolLongCall, AgentToolWait};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_session::messaging::receipts::TaskCaller;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunStateReader, read_run_provider, read_run_through};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::oneshot;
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
    // Terminal calls have no transcript to read after notification. Retain one full batch.
    terminal_results: Arc<Mutex<LruCache<String, Arc<BackgroundCall>>>>,
    dispatch: Arc<PortRegistration<Arc<dyn InboundDispatch>>>,
    messages: Arc<SessionMessageService>,
}

/// The provider and delivery rules of the acting run, including an independent helper.
pub(super) struct Caller {
    /// The provider that will receive the answer.
    pub(super) provider: ProviderId,
    /// How that provider waits for a reply.
    pub(super) wait: AgentToolWait,
    terminal: Option<ProviderId>,
    /// Whether this run has a parent and its own invocation settings.
    pub(super) child: bool,
    conversation: Option<SessionId>,
    handles: bool,
}

// After a committed handoff, sending an inline answer into a channel does not
// prove the caller took it. Give it back to the worker if the wait disappears.
struct InlineAnswer<T>(Option<(T, oneshot::Sender<T>)>);

impl<T> InlineAnswer<T> {
    fn take(mut self) -> T {
        self.0.take().expect("the caller takes the answer once").0
    }
}

impl<T> Drop for InlineAnswer<T> {
    fn drop(&mut self) {
        if let Some((answer, worker)) = self.0.take() {
            let _stopped = worker.send(answer);
        }
    }
}

impl BackgroundTasks {
    /// Uses the drivers' table so their transcript and helper hooks see the same tasks.
    pub(crate) fn new(ports: &DriverPorts, messages: Arc<SessionMessageService>) -> Self {
        let calls = messages
            .child_waits
            .get_or_init(|| Arc::clone(&ports.background_tasks));
        Self {
            calls: Arc::clone(calls),
            terminal_results: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(MAX_CALLS_IN_FLIGHT).expect("the terminal accepts calls"),
            ))),
            dispatch: Arc::clone(&ports.inbound_dispatch),
            messages,
        }
    }

    /// Runs a question on a single copy. Dropping its future stops that copy in its driver.
    pub(super) async fn hold_ask(
        &self,
        call: &CallbackToolInvocation,
        caller: Caller,
        copy_id: SideQuestionId,
        ask: BoxFuture<'static, ToolResult<SessionAskResult>>,
    ) -> Result<ToolResult<SessionAskResult>, String> {
        let Some(conversation) = caller.conversation.filter(|_| caller.handles) else {
            return Ok(ask.await);
        };
        let request = BackgroundStart {
            conversation,
            id: copy_id.to_string(),
            survives_restart: false,
            session_id: call.session_id,
            run_id: call.run_id,
            tool_call_id: call.tool_call_id.clone(),
            server: DAEMON_TOOL_SERVER_NAME.to_owned(),
            tool: call.tool_name.as_str().to_owned(),
            stop: CancellationToken::new(),
            record_stop: None,
        };
        self.hold_call(
            request,
            caller,
            ask,
            || {
                call.standing
                    .as_ref()
                    .filter(|held| !held.is_current())
                    .map(|_| Err(AgentToolError::Denied(CallbackToolStanding::REFUSAL.into())))
            },
            move |answer| match answer {
                Ok(answer) => BackgroundResult::Completed(answer.to_string()),
                Err(AgentToolError::Refused(words) | AgentToolError::Denied(words)) => {
                    BackgroundResult::Failed(words)
                }
                Err(AgentToolError::Failed(error)) => {
                    tracing::error!(
                        error = error.as_ref() as &(dyn Error + 'static),
                        "a background question failed"
                    );
                    BackgroundResult::Failed("The copy could not answer the question.".to_owned())
                }
            },
            None,
        )
        .await
    }

    /// Resolve the acting provider for waits and long calls. Fail if the run or binding is gone.
    pub(super) async fn caller_of(&self, call: &CallbackToolInvocation) -> ToolResult<Caller> {
        self.caller(
            call.session_id,
            call.run_id,
            call.terminal
                .as_ref()
                .map(|terminal| terminal.provider.clone()),
        )
        .await
    }

    async fn caller(
        &self,
        session: SessionId,
        run: RunId,
        terminal: Option<ProviderId>,
    ) -> ToolResult<Caller> {
        let directory = &self.messages.directory;
        let (provider, child, conversation) = if let Some(provider) = &terminal {
            (provider.clone(), false, Some(session))
        } else {
            let original = Arc::clone(directory);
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
                    let conversation = original
                        .conversation_for_run(reader, session, &binding)
                        .map_err(AgentToolError::failed)?;
                    Ok((
                        binding.provider,
                        parent.parent_run_id.is_some(),
                        conversation,
                    ))
                })
                .await?
        };
        let descriptor = directory
            .providers
            .descriptor(&provider)
            .map_err(AgentToolError::failed)?;
        Ok(Caller {
            provider,
            wait: descriptor.agent_tool_wait,
            terminal,
            child,
            conversation,
            handles: descriptor.agent_tool_long_call == AgentToolLongCall::DaemonHandle,
        })
    }

    // Register before reading: a run may end while its receipt or previous answer is being read.
    async fn reconcile_run(&self, task: &BackgroundCall) {
        if task.terminal.is_some() {
            return;
        }
        match read_run_through::<AgentToolError>(&self.messages.directory.pool, task.run_id).await {
            Ok(Some(run)) if !run.state.is_terminal() => {}
            Ok(_) => self.calls.end_run(task.run_id),
            Err(error) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    task_id = %task.id,
                    "could not read the background caller"
                );
            }
        }
    }

    // The outer result distinguishes the original response from a handle. A server gets its own
    // cancellation request and keeps being followed if it refuses. A local copy stops on drop.
    async fn hold_call<T: Send + 'static>(
        &self,
        mut call: BackgroundStart,
        caller: Caller,
        mut work: BoxFuture<'static, T>,
        withdrawn: impl FnOnce() -> Option<T> + Send,
        finish: impl FnOnce(T) -> BackgroundResult + Send + 'static,
        receipt: Option<AgentCallReceipt>,
    ) -> Result<T, String> {
        let started = Instant::now();
        tokio::select! {
            biased;
            result = &mut work => return Ok(result),
            () = self.messages.incoming(call.session_id), if !caller.child => {},
            () = sleep_until(started + HOLD) => {},
        }
        if let Some(refusal) = withdrawn() {
            return Ok(refusal);
        }
        let pending = if let Some(receipt) = &receipt {
            let pending = tokio::select! {
                biased;
                result = &mut work => return Ok(result),
                pending = receipt.background(call.conversation) => pending,
            };
            match pending {
                Ok(Some(commit)) => commit,
                Ok(None) => return Ok(work.await),
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "could not record the task, keeping its call in the foreground"
                    );
                    return Ok(work.await);
                }
            }
        } else {
            match self.record_question(&call, &caller) {
                Ok(commit) => commit,
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "could not record the background question, keeping it in the foreground"
                    );
                    return Ok(work.await);
                }
            }
        };
        // Enqueue and transfer are one uninterrupted step. Once the writer
        // owns a claim, the worker owns the same work even on disconnect.
        // A failed write returns that work to the original foreground wait.
        let (transfer, ready) = oneshot::channel();
        let tasks = self.clone();
        tokio::spawn(async move {
            if let Err(error) = pending.await {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "could not commit the handoff, keeping the call in the foreground"
                );
                let _withdrawn = transfer.send(Ok(work));
                return;
            }
            let handoff = match &receipt {
                Some(receipt) => receipt.handoff_after_commit().await,
                None => Some(false),
            };
            let transfer = if let Some(survives_restart) = handoff {
                call.survives_restart = survives_restart;
                Some(transfer)
            } else {
                // A task accepted during the commit could not be stored. Wait inline,
                // retaining the committed notification if the provider disconnects.
                let mut inline = transfer;
                tokio::select! {
                    () = inline.closed() => {}
                    answer = &mut work => {
                        let (worker, returned) = oneshot::channel();
                        let held = InlineAnswer(Some((answer, worker)));
                        drop(inline.send(Ok(async move { held.take() }.boxed())));
                        let Ok(unheard) = returned.await else {
                            return;
                        };
                        work = futures::future::ready(unheard).boxed();
                    }
                }
                None
            };
            let tool = call.tool.clone();
            let task = tasks
                .calls
                .start(call, caller.terminal, Some(started), caller.child);
            if let Some(transfer) = transfer {
                let seconds = started.elapsed().as_secs();
                let id = &task.id;
                let handle = format!(
                    "Tool \"{tool}\" is still running after {seconds}s. It was moved to the \
                     background as task {id} and keeps running; you'll receive a notification \
                     with the result when it completes. You can keep working in the meantime. \
                     To stop it, call task_stop with task_id \"{id}\"."
                );
                let _withdrawn = transfer.send(Err(handle));
            }
            tasks.reconcile_run(&task).await;
            let outcome = tasks
                .follow(&task, work.map(finish), receipt.is_some())
                .await;
            let outcome = task.finish(outcome);
            tasks
                .deliver(&task, &outcome, caller.child, receipt.as_ref())
                .await;
        });
        match ready
            .await
            .expect("the task worker returns its handle or the original work")
        {
            Ok(work) => Ok(work.await),
            Err(handle) => Err(handle),
        }
    }

    async fn follow(
        &self,
        task: &BackgroundCall,
        work: impl Future<Output = BackgroundResult>,
        server: bool,
    ) -> BackgroundResult {
        let mut work = std::pin::pin!(work);
        let run = async {
            tokio::select! {
                biased;
                result = &mut work => return result,
                () = task.stopped(), if !server => {
                    return BackgroundResult::Stopped(ToolCallEndCause::Stopped);
                }
                () = task.caller_ended.cancelled(), if server => {}
            }
            // A child can be interrupted without a final hook. The server still owes an
            // outcome, even if it refuses the stop or has to reconnect to receive it.
            if let Err(reason) = task.request_stop().await {
                tracing::error!(%reason, task_id = %task.id, "could not stop a child's task");
            }
            work.await
        };
        tokio::select! {
            biased;
            () = self.messages.stop.cancelled() =>
                BackgroundResult::Stopped(ToolCallEndCause::DaemonStop),
            result = run => result,
        }
    }

    async fn deliver(
        &self,
        task: &BackgroundCall,
        outcome: &BackgroundResult,
        child: bool,
        receipt: Option<&AgentCallReceipt>,
    ) {
        let stop = &self.messages.stop;
        // Leave the receipt in flight until its transcript can reconstruct the full answer.
        if stop
            .run_until_cancelled(task.reported.cancelled())
            .await
            .is_none()
        {
            return;
        }
        if child {
            let Some(receipt) = receipt else {
                return;
            };
            let result = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = task.notification_taken.cancelled() => receipt.delivered().await,
                () = task.caller_ended.cancelled() => receipt.abandon().await,
            };
            if let Err(error) = result {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    task_id = %task.id,
                    "could not settle an agent's task"
                );
            }
            return;
        }

        let id = QueueItemId::new(&task.id).expect("a task id is a UUID");
        let session = task.session_id;
        let body = outcome.text(&task.id, &task.label());
        let end = match receipt {
            Some(receipt) => receipt.delivery_statement(),
            None => Some(sidekicks_session::messaging::receipts::finish_question(
                session, id,
            )),
        };
        let Some(end) = end else {
            // The client stopped or the session's close already settled this receipt.
            self.calls.delivered(&task.id);
            return;
        };
        let target = TaskCaller {
            run: task.run_id,
            conversation: task.conversation,
            terminal: task.terminal.clone(),
            child,
        };
        let notified = {
            let notify = self
                .messages
                .queue_task_result(session, &target, id, body, end);
            tokio::pin!(notify);
            stop.run_until_cancelled(notify).await
        };
        match notified {
            Some(Ok(false)) => {
                let retired = if let Some(receipt) = receipt {
                    receipt.abandon().await.map_err(AgentToolError::failed)
                } else {
                    self.retire_question(session, id).await
                };
                if let Err(error) = retired {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        task_id = %task.id,
                        "could not settle a closed session's task"
                    );
                }
            }
            Some(Err(error)) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    session_id = %session,
                    task_id = %task.id,
                    "a background call could not notify its session"
                );
            }
            Some(Ok(true)) | None => {}
        }
        if task.terminal.is_some()
            && let Some(result) = self.calls.find(session, &task.id)
        {
            lock(&self.terminal_results).put(task.id.clone(), result);
        }
        self.calls.delivered(&task.id);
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
            self.check_owner(call, &task).await?;
            return Ok(outcome.text(&task.id, &task.label()));
        }
        Ok(format!("MCP task {id} ({}) is running.", task.label()))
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
            return Ok(outcome.text(&task.id, &task.label()));
        }
        super::session::acting_level(call)?;
        task.request_stop().await.map_err(AgentToolError::Refused)?;
        self.check_owner(call, &task).await?;
        if let Some(outcome) = task.result() {
            return Ok(outcome.text(&task.id, &task.label()));
        }
        Ok(format!(
            "Requested a stop for MCP task {id} ({}).",
            task.label()
        ))
    }

    async fn owned(
        &self,
        call: &CallbackToolInvocation,
        id: &str,
    ) -> ToolResult<Option<Arc<BackgroundCall>>> {
        let task = self.calls.find(call.session_id, id).or_else(|| {
            call.terminal.as_ref()?;
            lock(&self.terminal_results)
                .get(id)
                .filter(|task| task.session_id == call.session_id)
                .cloned()
        });
        let Some(task) = task else {
            return Ok(None);
        };
        if call.terminal.as_ref().map(|caller| &caller.provider) != task.terminal.as_ref() {
            return Err(unknown(id));
        }
        self.check_owner(call, &task).await?;
        Ok(Some(task))
    }

    async fn check_owner(
        &self,
        call: &CallbackToolInvocation,
        task: &BackgroundCall,
    ) -> ToolResult<()> {
        if task.terminal.is_none() {
            let directory = Arc::clone(&self.messages.directory);
            let conversation = task.conversation;
            let (session, current, original) = (call.session_id, call.run_id, task.run_id);
            let same = self
                .messages
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, AgentToolError>(
                        same_agent(reader, session, current, original)?
                            && current_conversation(reader, &directory, session, current)?
                                == Some(conversation),
                    )
                })
                .await?;
            if !same {
                return Err(unknown(&task.id));
            }
        }
        Ok(())
    }
}

fn current_conversation(
    reader: &rusqlite::Connection,
    directory: &crate::orchestration::session_directory::SessionDirectory,
    session: SessionId,
    run: RunId,
) -> ToolResult<Option<SessionId>> {
    let Some(binding) = read_run_provider(reader, &run)? else {
        return Ok(None);
    };
    directory
        .conversation_for_run(reader, session, &binding)
        .map_err(AgentToolError::failed)
}

fn same_agent(
    reader: &rusqlite::Connection,
    session: SessionId,
    current: RunId,
    original: RunId,
) -> ToolResult<bool> {
    RunAgentReader::new(reader)
        .same_conversation(&session, &current, &original)
        .map_err(AgentToolError::failed)
}

fn unknown(id: &str) -> AgentToolError {
    AgentToolError::Refused(format!("No MCP task {id} belongs to this conversation."))
}

fn record_stop(receipt: &AgentCallReceipt) -> RecordStop {
    let receipt = receipt.clone();
    Box::new(move || {
        let receipt = receipt.clone();
        async move {
            receipt
                .request_stop()
                .await
                .map_err(|error| error.to_string())
        }
        .boxed()
    })
}

impl AgentCalls for BackgroundTasks {
    fn hold(&self, call: AgentCall) -> BoxFuture<'_, AgentCallResult> {
        async move {
            let receipt = call.receipt;
            let caller = match self.caller(call.session_id, call.run_id, None).await {
                Ok(caller) => caller,
                Err(error) => {
                    receipt.complete().await?;
                    return Err(McpError::internal_error(error.to_string(), None));
                }
            };
            let Some(conversation) = caller.conversation.filter(|_| caller.handles) else {
                let result = call.work.await;
                receipt.complete().await?;
                return result;
            };
            let start = BackgroundStart {
                conversation,
                id: receipt.command_id().to_owned(),
                session_id: call.session_id,
                run_id: call.run_id,
                tool_call_id: call.tool_call_id,
                server: receipt.server_name().to_owned(),
                tool: receipt.tool_name().to_owned(),
                stop: call.stop,
                record_stop: Some(record_stop(&receipt)),
                survives_restart: false,
            };
            let background = receipt.clone();
            let result = self
                .hold_call(
                    start,
                    caller,
                    call.work,
                    || None,
                    move |result| background.background_result(result),
                    Some(receipt.clone()),
                )
                .await;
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
        self.messages
            .stop
            .run_until_cancelled(self.resume_mcp(call))
            .map(drop)
            .boxed()
    }
}
