//! The shared server's browser group, backed by the same session as the preview.

use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rmcp::model::Tool;
use sidekicks_agent::tools::group::{BrowserTools, ToolGroupLoading};
use sidekicks_browser::host::Browser;
use sidekicks_browser::tools::{BROWSER_LIST_PAGE_TOOLS, PageTools};
use sidekicks_contracts::callback_tool::BROWSER_CALL_PAGE_TOOL;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::agent_tools::AgentToolChanges;
use sidekicks_provider::driver::callback_tool::{
    BrowserToolCall, CallbackToolInvocation, CallbackToolResult,
};
use tokio_util::sync::CancellationToken;

use crate::ipc::local_gateway::page_host::PageHostRole;

/// The daemon's browser and its two ways of surfacing page tools.
pub(crate) struct SessionBrowser(pub(crate) Arc<Browser<PageHostRole>>);

fn page_tools(changes: AgentToolChanges) -> PageTools {
    match changes {
        AgentToolChanges::Relist => PageTools::Direct,
        AgentToolChanges::Reopen => PageTools::StandIns,
    }
}

/// The same fixed browser catalog feeds the picker and each spawn's admission.
pub(crate) static BROWSER_TOOLS: LazyLock<Vec<SessionCallbackTool>> = LazyLock::new(|| {
    sidekicks_browser::tools::builtins()
        .map(|tool| SessionCallbackTool {
            name: tool.name.to_string(),
            description: tool.description.as_deref().unwrap_or_default().to_owned(),
            input_schema: (*tool.input_schema).clone(),
        })
        .collect()
});

fn is_stand_in(name: &str) -> bool {
    matches!(name, BROWSER_LIST_PAGE_TOOLS | BROWSER_CALL_PAGE_TOOL)
}

/// A provider that lists live page tools has no use for their stand-ins.
pub(crate) fn offered_browser_tools(
    changes: AgentToolChanges,
) -> impl Iterator<Item = SessionCallbackTool> {
    BROWSER_TOOLS
        .iter()
        .filter(move |tool| changes == AgentToolChanges::Reopen || !is_stand_in(&tool.name))
        .cloned()
}

impl BrowserTools for SessionBrowser {
    fn builtins(&self) -> &'static [SessionCallbackTool] {
        &BROWSER_TOOLS
    }

    fn loading(&self, name: &str) -> ToolGroupLoading {
        if is_stand_in(name) {
            ToolGroupLoading::UpFront
        } else {
            ToolGroupLoading::Deferred
        }
    }

    fn list(
        &self,
        session: SessionId,
        changes: AgentToolChanges,
    ) -> BoxFuture<'_, Result<Vec<Tool>, CallbackToolPortError>> {
        Box::pin(self.0.list_tools(session, page_tools(changes)))
    }

    fn has_tool<'a>(
        &'a self,
        session: SessionId,
        changes: AgentToolChanges,
        name: &'a str,
    ) -> BoxFuture<'a, Result<bool, CallbackToolPortError>> {
        Box::pin(self.0.has_tool(session, page_tools(changes), name))
    }
}

impl SessionBrowser {
    /// Runs an admitted call with its MCP reply intact and cancels it if the client vanishes.
    pub(super) async fn call(
        &self,
        invocation: CallbackToolInvocation,
        call: BrowserToolCall,
    ) -> CallbackToolResult {
        let mode = match call {
            BrowserToolCall::Builtin(changes) => page_tools(changes),
            BrowserToolCall::Page => PageTools::Direct,
        };
        let cancel = CancellationToken::new();
        let _cancel_on_drop = cancel.clone().drop_guard();
        let reply = self
            .0
            .call_tool(
                invocation.session_id,
                mode,
                invocation.tool_name.as_str(),
                invocation.arguments,
                cancel,
            )
            .await;
        CallbackToolResult::Mcp(Box::new(reply))
    }
}
