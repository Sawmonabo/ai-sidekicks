//! The callback host dispatches approved calls to the daemon's tools.

use std::error::Error;
use std::sync::{Arc, LazyLock, OnceLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use sidekicks_agent::tools::bridge;
use sidekicks_agent::tools::group::AgentTool;
use sidekicks_agent::tools::session::{self, list, options, read, search};
use sidekicks_agent::tools::shell;
use sidekicks_provider::callback_tools::host::{CallbackToolExecutor, CallbackToolPortError};
use sidekicks_provider::driver::callback_tool::CallbackToolSessionLink;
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
use crate::agent_tools::session::{SessionActions, acting_level};
use crate::orchestration::session_directory::SessionDirectory;
use crate::orchestration::session_messages::states::StopOrigins;

/// Each session tool a handler answers, in the tools' order.
static ANSWERED_SESSION_TOOLS: LazyLock<Vec<AgentTool>> = LazyLock::new(|| {
    session::TOOLS
        .into_iter()
        .chain(bridge::TOOLS)
        .chain(shell::TOOLS)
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
pub(crate) type OfferedSessionTools = Arc<OnceLock<SessionToolOffer>>;

/// The provider-facing tools and the startup failure behind any missing capability.
pub(crate) struct SessionToolOffer {
    /// The tools a session can call in this process.
    pub(crate) tools: &'static [AgentTool],
    /// A cause safe to show in Runtime, without paths or credential store details.
    pub(crate) failure: Option<String>,
}

/// The machine's callback tool names and descriptions before provider and session filters.
pub(crate) fn callback_tools(
    tools: &[AgentTool],
) -> impl Iterator<Item = (&'static str, &'static str)> {
    tools
        .iter()
        .map(|tool| (tool.description.name, tool.description.summary))
        .chain(
            crate::agent_tools::browser::BROWSER_TOOLS
                .iter()
                .map(|tool| (tool.name.as_str(), tool.description.as_str())),
        )
}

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
    /// The same operations available through the session controls.
    pub(crate) actions: SessionActions,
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
    /// Commands run in the session's shared terminals.
    pub(crate) shells: super::shell::ShellTools,
    /// Workflow tools for the calling turn.
    pub(crate) workflows: super::workflow::WorkflowExecutor,
    /// The key `session_read`'s line cursors are drawn under; `None` where the tool-server key
    /// could not be read at the start, when no session is offered `session_read`.
    pub(crate) cursor_key: Option<LineCursorKey>,
}

/// Why a call reached no handler or could not run.
#[derive(Debug, thiserror::Error)]
enum SessionToolExecutorError {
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
        access: Option<sidekicks_provider::run::posture::SharedShellAccess>,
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
            // The row and directory reads can both outlast the turn to stop.
            let stop_origins = (tool_name == session::stop::DESCRIPTION.name).then(|| {
                self.actions
                    .messages
                    .states
                    .stop_origins(invocation.session_id, invocation.terminal.is_some())
            });
            let mut row = self.start_row(&invocation).await?;
            let mut invocation = invocation;
            let arguments = std::mem::take(&mut invocation.arguments);
            let mut links = Vec::new();
            let result = self
                .session_call(
                    &invocation,
                    access,
                    arguments,
                    &mut links,
                    row.as_mut(),
                    stop_origins,
                )
                .await;
            // The tool may already have created a session or delivered a message.
            // A failed transcript write must not replace that outcome.
            if let Some(row) = row
                && let Err(error) = self.end_row(&invocation, row, &result).await
            {
                tracing::error!(
                    tool = invocation.tool_name.as_str(),
                    error = error.as_ref() as &(dyn Error + 'static),
                    "a session tool finished but its final transcript row could not be stored"
                );
            }
            match result {
                Ok(text) => Ok(CallbackToolResult::Completed {
                    output: Some(Value::String(text)),
                    session_links: links,
                }),
                Err(AgentToolError::Denied(words)) => {
                    Ok(CallbackToolResult::Denied { error: Some(words) })
                }
                Err(AgentToolError::Refused(words)) => {
                    Ok(CallbackToolResult::Failed { error: Some(words) })
                }
                Err(AgentToolError::Failed(error)) => {
                    tracing::error!(
                        session_id = %invocation.session_id,
                        tool = invocation.tool_name.as_str(),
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

// The call's arguments as its tool's contract types them; the received check took them already,
// so a failure here is a fault in the daemon.
fn arguments_of<Arguments: DeserializeOwned>(
    arguments: Map<String, Value>,
) -> Result<Arguments, AgentToolError> {
    serde_json::from_value(Value::Object(arguments)).map_err(AgentToolError::failed)
}

impl SessionToolExecutor {
    async fn session_call(
        &self,
        call: &CallbackToolInvocation,
        access: Option<sidekicks_provider::run::posture::SharedShellAccess>,
        arguments: Map<String, Value>,
        links: &mut Vec<CallbackToolSessionLink>,
        row: Option<&mut sidekicks_contracts::session::tool::SessionToolUpdatedPayload>,
        stop_origins: Option<StopOrigins>,
    ) -> Result<String, AgentToolError> {
        let caller = &call.session_id;
        let name = call.tool_name.as_str();
        if call.terminal.is_some() && matches!(name, shell::LIST | shell::RUN | shell::WAIT) {
            return Err(AgentToolError::Refused(
                "Only a hosted session has shared shells.".to_owned(),
            ));
        }
        match name {
            shell::LIST => return self.shells.list(&self.pool, *caller, call.run_id).await,
            shell::RUN => {
                return self
                    .shells
                    .run(
                        &self.pool,
                        &self.providers,
                        call,
                        access.ok_or_else(super::shell::access_refused)?,
                        arguments_of(arguments)?,
                    )
                    .await;
            }
            shell::WAIT => {
                return self
                    .shells
                    .wait(&self.pool, *caller, call.run_id, arguments_of(arguments)?)
                    .await;
            }
            _ => {}
        }
        if name == options::DESCRIPTION.name {
            return list_session_options(
                &self.pool,
                &self.branches,
                &self.providers,
                &self.actions.forks.creation,
                row,
            )
            .await;
        }
        if name == list::DESCRIPTION.name {
            return list_sessions(
                &self.directory,
                &self.line_reads,
                &self.providers,
                caller,
                arguments_of(arguments)?,
                row,
            )
            .await;
        }
        if name == search::DESCRIPTION.name {
            let sources = SessionSearchSources {
                directory: &self.directory,
                line_reads: &self.line_reads,
                providers: &self.providers,
                index: &self.index,
                related: &self.related,
            };
            return search_sessions(&sources, caller, arguments_of(arguments)?, row).await;
        }
        if name == read::DESCRIPTION.name {
            let key = self
                .cursor_key
                .as_ref()
                .ok_or_else(|| AgentToolError::failed(SessionToolExecutorError::NoCursorKey))?;
            return read_session(
                &self.directory,
                &self.sessions,
                key,
                caller,
                arguments_of(arguments)?,
            )
            .await;
        }
        if name == sidekicks_agent::tools::tasks::OUTPUT {
            return self
                .actions
                .tasks
                .output(call, arguments_of(arguments)?)
                .await;
        }
        if name == sidekicks_agent::tools::tasks::STOP {
            return self
                .actions
                .tasks
                .stop(call, arguments_of(arguments)?)
                .await;
        }
        if name == session::remind::DESCRIPTION.name {
            acting_level(call)?;
            return self.remind(call, arguments_of(arguments)?, row).await;
        }
        let listing = self
            .directory
            .read_entries()
            .await
            .map_err(AgentToolError::failed)?;
        if name != session::wait::DESCRIPTION.name {
            acting_level(call)?;
        }
        if let Some(origins) = stop_origins {
            return self
                .stop(call, &listing, arguments_of(arguments)?, origins)
                .await;
        }
        match name {
            name if name == session::update::DESCRIPTION.name => {
                self.update(call, &listing, arguments_of(arguments)?).await
            }
            name if name == session::group::DESCRIPTION.name => {
                self.group(call, &listing, arguments_of(arguments)?).await
            }
            name if name == session::ask::DESCRIPTION.name => {
                self.ask(call, &listing, arguments_of(arguments)?, links)
                    .await
            }
            name if name == session::start::DESCRIPTION.name => {
                self.start(call, &listing, arguments_of(arguments)?, links, row)
                    .await
            }
            name if name == session::send::DESCRIPTION.name => {
                self.send(call, &listing, arguments_of(arguments)?, links)
                    .await
            }
            name if name == session::wait::DESCRIPTION.name => {
                self.wait(call, &listing, arguments_of(arguments)?).await
            }
            _ => Err(AgentToolError::Refused(format!("Unknown tool: {name}"))),
        }
    }
}
