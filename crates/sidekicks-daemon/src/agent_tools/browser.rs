//! The shared server's browser group, backed by the same session as the preview.

use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use rmcp::model::{CallToolRequestParams, Tool};
use sidekicks_agent::tools::group::{BrowserTools, ToolGroupLoading};
use sidekicks_browser::host::Browser;
use sidekicks_browser::tools::{Admission, PageTools, ToolTarget, is_stand_in};
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::CallbackToolPortError;
use sidekicks_provider::driver::agent_tools::AgentToolChanges;
use sidekicks_provider::driver::callback_tool::{
    BrowserTarget, BrowserToolCall, CallbackToolInvocation, CallbackToolResult,
    CallbackToolStanding,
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

/// A provider that lists live page tools has no use for their stand-ins.
pub(crate) fn offered_browser_tools(
    changes: AgentToolChanges,
) -> impl Iterator<Item = SessionCallbackTool> {
    let mode = page_tools(changes);
    BROWSER_TOOLS
        .iter()
        .filter(move |tool| mode.offers_builtin(&tool.name))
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

    fn admit<'a>(
        &'a self,
        session: SessionId,
        changes: AgentToolChanges,
        request: &'a CallToolRequestParams,
        standing: CallbackToolStanding,
    ) -> BoxFuture<'a, Result<Option<CallbackToolStanding>, CallbackToolPortError>> {
        Box::pin(async move {
            let selected = self
                .0
                .select_tool(
                    session,
                    page_tools(changes),
                    &request.name,
                    request.arguments.as_ref(),
                )
                .await?;
            let selected = match selected {
                None => return Ok(None),
                Some(ToolTarget::Session) => return Ok(Some(standing)),
                Some(ToolTarget::Page(selected)) => selected,
            };
            let original = selected.clone();
            let mut standing = standing;
            standing.browser_target = Some(BrowserTarget {
                identity: selected.identity(),
                page_id: selected.page_id().cloned(),
            });
            Ok(Some(
                standing
                    .requiring(move || original.is_current())
                    .until(selected.until_changed()),
            ))
        })
    }
}

impl SessionBrowser {
    /// A disconnected waiter can prevent a new action. The browser keeps ownership
    /// of input already dispatched, including the corresponding release.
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
        let Some(standing) = invocation.standing else {
            return CallbackToolResult::expired();
        };
        let browser = Arc::clone(&self.0);
        let result = tokio::spawn(async move {
            let current = || standing.is_current();
            let action = browser.call_tool(
                invocation.session_id,
                mode,
                invocation.tool_name.as_str(),
                invocation.arguments,
                Admission::new(
                    standing.browser_target.as_ref().and_then(|target| {
                        target.page_id.as_ref().map(|page| (page, target.identity))
                    }),
                    &cancel,
                    &current,
                ),
            );
            tokio::pin!(action);
            tokio::select! {
                result = &mut action => result,
                () = standing.until_lost() => {
                    cancel.cancel();
                    action.await
                }
            }
        })
        .await;
        match result {
            Ok(Some(reply)) => CallbackToolResult::Mcp(Box::new(reply)),
            Ok(None) => CallbackToolResult::expired(),
            Err(error) => CallbackToolResult::Failed {
                error: Some(error.to_string()),
            },
        }
    }
}
