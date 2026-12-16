//! The executor the callback-tool host runs each allowed call to a session tool through: one
//! handler per tool the daemon answers, keyed by the tool's name, over the reads they share. The
//! tools every session is offered are the ones this table answers, in the tools' own order, but
//! `session_read` where the daemon's life has no tool-server key to draw its line cursors under.

use std::error::Error;
use std::sync::{Arc, LazyLock, OnceLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sidekicks_agent::tools::bridge;
use sidekicks_agent::tools::group::AgentTool;
use sidekicks_agent::tools::session::{self, list, options, read, search};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::{CallbackToolExecutor, CallbackToolPortError};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolResult};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::related::ranking::SessionRelatedRanking;
use sidekicks_session::search::index::live::LiveIndex;
use sidekicks_session::service::SessionService;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::git::worktree::branch_list::BranchListReader;

use crate::agent_tools::AgentToolError;
use crate::agent_tools::session::list::{SessionLineReads, list_sessions};
use crate::agent_tools::session::options::list_session_options;
use crate::agent_tools::session::read::output::LineCursorKey;
use crate::agent_tools::session::read::read_session;
use crate::agent_tools::session::search::{SessionSearchSources, search_sessions};
use crate::orchestration::session_directory::SessionDirectory;

/// One session tool's handler: answers a call `caller` made with `arguments`, which the tool's
/// received check took, in the text the calling model reads.
type SessionToolHandler = for<'call> fn(
    &'call SessionToolExecutor,
    SessionId,
    Map<String, Value>,
) -> BoxFuture<'call, Result<String, AgentToolError>>;

/// Each session tool the daemon answers, by its name, in the tools' own order.
const SESSION_TOOL_HANDLERS: [(&str, SessionToolHandler); 4] = [
    (list::DESCRIPTION.name, answer_list),
    (search::DESCRIPTION.name, answer_search),
    (options::DESCRIPTION.name, answer_options),
    (read::DESCRIPTION.name, answer_read),
];

/// Each session tool a handler answers, in the tools' order.
static ANSWERED_SESSION_TOOLS: LazyLock<Vec<AgentTool>> = LazyLock::new(|| {
    session::TOOLS
        .into_iter()
        .filter(|tool| handler_of(tool.description.name).is_some())
        .chain(bridge::TOOLS)
        .chain(super::workflow::tools())
        .collect()
});

/// Each session tool a handler answers with no tool-server key: all but `session_read`.
static ANSWERED_SESSION_TOOLS_WITHOUT_KEY: LazyLock<Vec<AgentTool>> = LazyLock::new(|| {
    ANSWERED_SESSION_TOOLS
        .iter()
        .copied()
        .filter(|tool| tool.description.name != read::DESCRIPTION.name)
        .collect()
});

/// The session tools a daemon's life offers every session, fixed by its start once the
/// tool-server key's read ended, before the first spawn, which reads it.
pub(crate) type OfferedSessionTools = Arc<OnceLock<&'static [AgentTool]>>;

/// The session tools every session is offered in a daemon life where `has_key` says the
/// tool-server key was read: each one a handler answers, in the tools' order, but `session_read`
/// with no key, whose line cursors are drawn under it.
pub(crate) fn offered_session_tools(has_key: bool) -> &'static [AgentTool] {
    if has_key {
        &ANSWERED_SESSION_TOOLS
    } else {
        &ANSWERED_SESSION_TOOLS_WITHOUT_KEY
    }
}

/// The reads the session tools' handlers answer from, and the host's executor over them.
pub(crate) struct SessionToolExecutor {
    /// The browser behind the session's preview and its tool calls.
    pub(crate) browser: Arc<super::browser::SessionBrowser>,
    /// The six agent tools share this session's callback host and approval gate.
    pub(crate) bridge: Arc<super::bridge::AgentBridge>,
    /// Every session a tool can name.
    pub(crate) directory: Arc<SessionDirectory>,
    /// Each listed session's line.
    pub(crate) line_reads: SessionLineReads,
    /// The drivers, read for their sessions typed in a terminal and their models.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The daemon's read connections.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The session search index.
    pub(crate) index: Arc<LiveIndex>,
    /// Why one session is related to another.
    pub(crate) related: Arc<SessionRelatedRanking>,
    /// Each project's branches.
    pub(crate) branches: Arc<BranchListReader>,
    /// The sessions' transcripts.
    pub(crate) sessions: Arc<SessionService>,
    /// Workflow tools for the calling turn.
    pub(crate) workflows: super::workflow::WorkflowExecutor,
    /// The key `session_read`'s line cursors are drawn under; `None` where the tool-server key
    /// could not be read at the start, when no session is offered `session_read`.
    pub(crate) cursor_key: Option<LineCursorKey>,
}

/// Why a call reached no handler or could not run.
#[derive(Debug, thiserror::Error)]
enum SessionToolExecutorError {
    /// The call names a tool no handler answers.
    #[error("the daemon answers no session tool named {0}")]
    NoHandler(String),
    /// The tool-server key could not be read at the start, so no line cursor can be drawn.
    #[error(
        "session_read is unavailable: the daemon could not read its tool-server key from the \
         credential store when it started"
    )]
    NoCursorKey,
}

impl CallbackToolExecutor for SessionToolExecutor {
    /// Runs the call through its tool's handler: its text answers a completed call, a refusal
    /// answers it failed with the refusal's words, and a failed read fails it, logged with its
    /// causes.
    fn execute(
        &self,
        invocation: CallbackToolInvocation,
    ) -> BoxFuture<'_, Result<CallbackToolResult, CallbackToolPortError>> {
        async move {
            if let Some(call) = invocation.browser {
                return Ok(self.browser.call(invocation, call).await);
            }
            let tool_name = invocation.tool_name.as_str();
            if tool_name == bridge::ATTACHED_TOOL.description.name {
                let queue = self
                    .bridge
                    .queue
                    .upgrade()
                    .ok_or("The run queue has stopped.")?;
                return Ok(queue.call_workflow_tool(invocation).await);
            }
            if bridge::TOOLS
                .iter()
                .any(|tool| tool.description.name == tool_name)
            {
                return self.bridge.execute(invocation).await;
            }
            if let Some(answer) = super::workflow::handler_of(tool_name) {
                return self.workflows.execute(&self.pool, invocation, answer).await;
            }
            let handler = handler_of(tool_name)
                .ok_or_else(|| SessionToolExecutorError::NoHandler(tool_name.to_owned()))?;
            match handler(self, invocation.session_id, invocation.arguments).await {
                Ok(text) => Ok(CallbackToolResult::Completed {
                    output: Some(Value::String(text)),
                    session_links: Vec::new(),
                }),
                Err(AgentToolError::Refused(words)) => {
                    Ok(CallbackToolResult::Failed { error: Some(words) })
                }
                Err(AgentToolError::Failed(error)) => {
                    tracing::error!(
                        session_id = %invocation.session_id,
                        tool = tool_name,
                        error = error.as_ref() as &(dyn Error + 'static),
                        "a session tool's call failed in the daemon"
                    );
                    Err(error)
                }
            }
        }
        .boxed()
    }
}

// The handler of the session tool `tool_name`; `None` for one the daemon does not answer.
fn handler_of(tool_name: &str) -> Option<SessionToolHandler> {
    SESSION_TOOL_HANDLERS
        .into_iter()
        .find_map(|(name, handler)| (name == tool_name).then_some(handler))
}

// The call's arguments as its tool's contract types them; the received check took them already,
// so a failure here is a fault in the daemon.
fn arguments_of<Arguments: DeserializeOwned>(
    arguments: Map<String, Value>,
) -> Result<Arguments, AgentToolError> {
    serde_json::from_value(Value::Object(arguments)).map_err(AgentToolError::failed)
}

fn answer_list(
    executor: &SessionToolExecutor,
    caller: SessionId,
    arguments: Map<String, Value>,
) -> BoxFuture<'_, Result<String, AgentToolError>> {
    async move {
        list_sessions(
            &executor.directory,
            &executor.line_reads,
            &executor.providers,
            &caller,
            arguments_of(arguments)?,
        )
        .await
    }
    .boxed()
}

fn answer_search(
    executor: &SessionToolExecutor,
    caller: SessionId,
    arguments: Map<String, Value>,
) -> BoxFuture<'_, Result<String, AgentToolError>> {
    async move {
        let sources = SessionSearchSources {
            directory: &executor.directory,
            line_reads: &executor.line_reads,
            providers: &executor.providers,
            index: &executor.index,
            related: &executor.related,
        };
        search_sessions(&sources, &caller, arguments_of(arguments)?).await
    }
    .boxed()
}

// `session_options` takes no arguments.
fn answer_options(
    executor: &SessionToolExecutor,
    _caller: SessionId,
    _arguments: Map<String, Value>,
) -> BoxFuture<'_, Result<String, AgentToolError>> {
    list_session_options(&executor.pool, &executor.branches, &executor.providers).boxed()
}

fn answer_read(
    executor: &SessionToolExecutor,
    caller: SessionId,
    arguments: Map<String, Value>,
) -> BoxFuture<'_, Result<String, AgentToolError>> {
    async move {
        let cursor_key = executor
            .cursor_key
            .as_ref()
            .ok_or_else(|| AgentToolError::failed(SessionToolExecutorError::NoCursorKey))?;
        read_session(
            &executor.directory,
            &executor.sessions,
            cursor_key,
            &caller,
            arguments_of(arguments)?,
        )
        .await
    }
    .boxed()
}
