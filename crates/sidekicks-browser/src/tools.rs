//! The agent tool group is scoped to one session's current page. Only the page's own
//! registered tools are dynamic. A provider that cannot re-list uses two fixed calls.

mod actions;
pub(crate) mod events;
pub(crate) mod network;
mod output;

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use crate::saves::output_folder;
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use serde_json::{Map, Value, json};
use sidekicks_contracts::preview::page::{
    PreviewNavigationTarget, PreviewPage, PreviewPageId, PreviewPageNavigateRequest,
    PreviewPageRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::working_folder::read_working_folder;
use tokio_util::sync::CancellationToken;

use crate::cdp::{Connection, Page, Result, field};
use crate::host::{Browser, OpenPage};
use crate::page_link::PageLink;
use crate::pages::{self, Session};
use output::Output;

/// Reads the current page's own tools even if it registered them during the turn.
pub const BROWSER_LIST_PAGE_TOOLS: &str = "browser_list_page_tools";
/// Invokes a page tool named in the request.
pub const BROWSER_CALL_PAGE_TOOL: &str = "browser_call_page_tool";

/// Restore an outstanding debugger override even when the call that owns it is dropped.
struct Cleanup {
    connection: Arc<Connection>,
    session: String,
    method: &'static str,
    parameters: Option<Value>,
}

impl Cleanup {
    fn new(page: &Page, method: &'static str, params: Value) -> Self {
        Self {
            connection: Arc::clone(&page.connection),
            session: page.session.clone(),
            method,
            parameters: Some(params),
        }
    }

    fn complete(mut self) {
        self.parameters = None;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(params) = self.parameters.take() {
            let connection = Arc::clone(&self.connection);
            let session = self.session.clone();
            let method = self.method;
            tokio::spawn(async move {
                if let Err(error) = connection.call(Some(&session), method, params).await {
                    tracing::debug!(
                        error = error.as_ref(),
                        "Browser action ended after its page closed"
                    );
                }
            });
        }
    }
}

/// How this provider discovers the page's own tools.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PageTools {
    /// The provider re-lists on a tool change.
    Direct,
    /// Tool definitions are fixed for the duration of the turn.
    StandIns,
}

struct Builtin {
    tool: Tool,
    check: jsonschema::Validator,
}

static TOOLS: LazyLock<Vec<Builtin>> = LazyLock::new(|| {
    let mut tools: Vec<Tool> = serde_json::from_str(include_str!(
        "../../sidekicks-daemon/js/dist/playwright/tools.json"
    ))
    .expect("bundled Playwright schemas");
    tools.retain(|tool| tool.name != "browser_run_code_unsafe");
    tools.push(Tool::new(
        BROWSER_LIST_PAGE_TOOLS,
        "List the tools the current page offers and the arguments each takes.",
        Arc::new(Map::from_iter([("type".to_owned(), "object".into())])),
    ));
    let arguments = json!({"type":"object","properties":{
        "name":{"type":"string"},"arguments":{"type":"object"}
    },"required":["name"],"additionalProperties":false});
    tools.push(Tool::new(
        BROWSER_CALL_PAGE_TOOL,
        "Call a tool the current page offers by name with its arguments.",
        Arc::new(arguments.as_object().expect("schema").clone()),
    ));
    tools
        .into_iter()
        .map(|tool| {
            let check = jsonschema::validator_for(&Value::Object((*tool.input_schema).clone()))
                .expect("bundled input schema");
            Builtin { tool, check }
        })
        .collect()
});

/// The workflow allowlist and the shared server use the same definitions as a running agent.
pub fn builtins() -> impl Iterator<Item = &'static Tool> {
    TOOLS.iter().map(|builtin| &builtin.tool)
}

/// Machine-wide browser tool routing and output storage.
pub(crate) struct AgentTools {
    /// The daemon root containing the private storage of each session.
    pub(crate) data_folder: PathBuf,
    changed: OnceLock<Arc<dyn Fn(SessionId) + Send + Sync>>,
}

impl AgentTools {
    /// Retains the storage root without opening a browser.
    pub(crate) fn new(data_folder: PathBuf) -> Self {
        Self {
            data_folder,
            changed: OnceLock::new(),
        }
    }
}

fn page_tools(page: &Page) -> Vec<Tool> {
    page.events()
        .tools()
        .into_iter()
        .filter(|tool| {
            tool.name != "browser_run_code_unsafe"
                && !TOOLS.iter().any(|builtin| builtin.tool.name == tool.name)
        })
        .collect()
}

fn fixed(name: &str) -> bool {
    matches!(name, BROWSER_LIST_PAGE_TOOLS | BROWSER_CALL_PAGE_TOOL)
}

fn current(session: &Session) -> Option<PreviewPage> {
    let frame = session.updates.borrow();
    frame
        .pages
        .get(usize::try_from(frame.active_index.get()).ok()?)
        .cloned()
}

impl<L: PageLink + 'static> Browser<L> {
    /// Installs the daemon's list-changed signal once per machine.
    pub fn follow_tool_changes(&self, signal: Arc<dyn Fn(SessionId) + Send + Sync>) {
        self.inner.tools.changed.get_or_init(|| signal);
    }

    /// Attaches this page’s current session routes and dynamic-tool signal.
    pub(crate) async fn tool_events(&self, session: &Arc<Session>, page: &Page) -> Result<()> {
        let weak = Arc::downgrade(&self.inner);
        let id = session.id;
        page.events().bind(
            Arc::clone(&session.network),
            Box::new(move || {
                if let Some(runtime) = weak.upgrade()
                    && let Some(changed) = runtime.tools.changed.get()
                {
                    changed(id);
                }
            }),
        );
        session.network.initialize(page).await?;
        page.send("Network.enable", json!({})).await?;
        if let Err(error) = page.send("WebMCP.enable", json!({})).await {
            tracing::debug!(
                error = error.as_ref(),
                "This Chromium does not report page tools"
            );
        }
        Ok(())
    }

    /// A change of active page changes which page tools an agent may call.
    pub(crate) fn selection_changed(&self, id: SessionId) {
        if let Some(changed) = self.inner.tools.changed.get() {
            changed(id);
        }
    }

    /// Resolves the grant for a name without cloning the static schemas or re-reading the DOM.
    pub async fn has_tool(&self, id: SessionId, mode: PageTools, name: &str) -> Result<bool> {
        if name == "browser_run_code_unsafe" {
            return Ok(false);
        }
        if builtins().any(|tool| tool.name == name) {
            return Ok(mode == PageTools::StandIns || !fixed(name));
        }
        if mode == PageTools::StandIns {
            return Ok(false);
        }
        let session = self.inner.pages.session(id).await?;
        let live = session.live.lock().await;
        Ok(current(&session)
            .and_then(|tab| live.get(&tab.page_id))
            .is_some_and(|view| view.page.events().has_tool(name)))
    }

    /// Lists the built-ins and, where supported, the active page's dynamic tools.
    pub async fn list_tools(&self, session: SessionId, mode: PageTools) -> Result<Vec<Tool>> {
        let mut tools: Vec<_> = builtins()
            .filter(|tool| mode == PageTools::StandIns || !fixed(tool.name.as_ref()))
            .cloned()
            .collect();
        if mode == PageTools::Direct {
            let session = self.inner.pages.session(session).await?;
            let live = session.live.lock().await;
            if let Some(tab) = current(&session)
                && let Some(view) = live.get(&tab.page_id)
            {
                tools.extend(page_tools(&view.page));
            }
        }
        Ok(tools)
    }

    /// Runs an approved tool with the request's cancellation and a bounded wait.
    pub async fn call_tool(
        &self,
        session: SessionId,
        mode: PageTools,
        name: &str,
        arguments: Map<String, Value>,
        cancel: CancellationToken,
    ) -> CallToolResult {
        let timeout = if name == "browser_wait_for" {
            arguments
                .get("time")
                .and_then(Value::as_f64)
                .and_then(|value| Duration::try_from_secs_f64(value).ok())
                .unwrap_or_default()
                .saturating_add(Duration::from_secs(60))
        } else {
            Duration::from_secs(60)
        };
        let execute = self.execute(session, mode, name, Value::Object(arguments));
        let message = match tokio::time::timeout(timeout, cancel.run_until_cancelled(execute)).await
        {
            Ok(Some(Ok(content))) => return CallToolResult::success(content),
            Ok(Some(Err(error))) => error.to_string(),
            Ok(None) => "The browser call was canceled.".to_owned(),
            Err(_) => "The browser call timed out.".to_owned(),
        };
        CallToolResult::error(vec![ContentBlock::text(format!("### Error\n{message}"))])
    }

    async fn execute(
        &self,
        id: SessionId,
        mode: PageTools,
        name: &str,
        args: Value,
    ) -> Result<Vec<ContentBlock>> {
        let builtin = TOOLS.iter().find(|builtin| builtin.tool.name == name);
        if let Some(builtin) = builtin {
            if fixed(name) && mode != PageTools::StandIns {
                return Err("No such browser tool.".into());
            }
            if let Err(error) = builtin.check.validate(&args) {
                return Err(format!("Invalid arguments for tool \"{name}\":\n✖ {error}").into());
            }
        } else if mode == PageTools::StandIns {
            return Err("No such browser tool.".into());
        }

        let session = self.inner.pages.session(id).await?;
        let mut output = Output::new(output_folder(&self.inner.tools.data_folder, id));
        if matches!(
            name,
            "browser_route"
                | "browser_unroute"
                | "browser_route_list"
                | "browser_network_state_set"
        ) {
            output.result(session.network.change(&session, name, &args).await?);
            return Ok(output.finish());
        }
        if name == "browser_tabs" || name == "browser_close" {
            self.tabs(&session, name, &args).await?;
            output.tabs(&session);
            return Ok(output.finish());
        }
        if name == "browser_navigate" {
            let url = pages::address(field(&args, "url")?)?;
            let page_id = current(&session).map_or_else(new_id, |tab| tab.page_id);
            let loaded = self.load(id, page_id, url, OpenPage::Tool).await?;
            output.code(format!(
                "await page.goto({});",
                output::quoted(loaded.address.as_str())
            ));
        } else if name == "browser_navigate_back" {
            let tab = current(&session).ok_or("No page is open.")?;
            self.navigate(PreviewPageNavigateRequest {
                session_id: id,
                page_id: tab.page_id,
                to: PreviewNavigationTarget::Back {},
            })
            .await?;
            output.code("await page.goBack();".to_owned());
        }
        let mut live = session.live.lock().await;
        let mut tab = current(&session).ok_or("No page is open. Open a web address first.")?;
        let page = self.ensure(&session, &mut live, &tab, None, false).await?;
        let events = page.events();
        match name {
            BROWSER_LIST_PAGE_TOOLS => {
                output.result(serde_json::to_string_pretty(&page_tools(page))?)
            }
            BROWSER_CALL_PAGE_TOOL => {
                let name = field(&args, "name")?;
                let input = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if !page_tools(page).iter().any(|tool| tool.name == name) {
                    return Err(format!("Page tool '{name}' is no longer available.").into());
                }
                output.result(events.invoke(page, name, &input).await?);
            }
            _ if builtin.is_none() => output.result(events.invoke(page, name, &args).await?),
            "browser_console_messages" => {
                output
                    .text_or_file(&args, events.messages(field(&args, "level")?))
                    .await?
            }
            "browser_network_requests" => {
                output.text_or_file(&args, events.requests(&args)?).await?
            }
            "browser_network_request" => {
                output
                    .text_or_file(&args, events.request(page, &args).await?)
                    .await?
            }
            "browser_take_screenshot" => output.screenshot(page, &args).await?,
            "browser_evaluate" => {
                output
                    .text_or_file(&args, actions::evaluate(page, &args).await?)
                    .await?
            }
            "browser_find" => {
                output
                    .text_or_file(&args, actions::find(page, &args).await?)
                    .await?
            }
            "browser_snapshot" => {}
            "browser_navigate" | "browser_navigate_back" => {}
            _ => {
                let paths = if args["paths"].is_array() {
                    self.uploads(id, &args["paths"]).await?
                } else {
                    Vec::new()
                };
                let intercept = if name == "browser_click" {
                    let guard = Cleanup::new(
                        page,
                        "Page.setInterceptFileChooserDialog",
                        json!({"enabled":false}),
                    );
                    page.send(
                        "Page.setInterceptFileChooserDialog",
                        json!({"enabled":true}),
                    )
                    .await?;
                    Some(guard)
                } else {
                    None
                };
                let action = actions::perform(page, name, &args, &paths).await;
                if let Some(guard) = intercept {
                    page.send(
                        "Page.setInterceptFileChooserDialog",
                        json!({"enabled":false}),
                    )
                    .await?;
                    guard.complete();
                }
                output.code(action?);
            }
        }
        if name == "browser_snapshot" || output.acted() {
            if output.acted() {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            if let Some(modal) = events.modal() {
                output.modal(&modal);
            } else {
                page.refresh(&mut tab).await?;
                output.page(&tab);
                output
                    .snapshot(page, &args, name == "browser_snapshot")
                    .await?;
            }
        }
        for path in session.saved.take() {
            output.result(format!("Downloaded file saved to {}", path.display()));
        }
        Ok(output.finish())
    }

    async fn uploads(&self, id: SessionId, paths: &Value) -> Result<Vec<String>> {
        let folder = self
            .inner
            .pages
            .pool
            .read(ReadLength::Short, move |connection| -> Result<_> {
                read_working_folder(connection, &id)?
                    .working_folder
                    .ok_or_else(|| "The session has no working folder.".into())
            })
            .await?;
        let root = tokio::fs::canonicalize(folder).await?;
        let mut files = Vec::new();
        for path in paths.as_array().into_iter().flatten() {
            let file =
                tokio::fs::canonicalize(root.join(path.as_str().ok_or("Invalid upload path.")?))
                    .await?;
            if !file.starts_with(&root) {
                return Err("The upload path is outside the session's working folder.".into());
            }
            files.push(
                file.to_str()
                    .ok_or("The upload path is not UTF-8.")?
                    .to_owned(),
            );
        }
        Ok(files)
    }

    async fn tabs(&self, session: &Arc<Session>, name: &str, args: &Value) -> Result<()> {
        let action = if name == "browser_close" {
            "close"
        } else {
            field(args, "action")?
        };
        if action == "list" {
            return Ok(());
        }
        if action == "new" {
            if let Some(url) = args["url"].as_str() {
                self.load(session.id, new_id(), pages::address(url)?, OpenPage::Tool)
                    .await?;
            } else {
                self.blank(session, new_id()).await?;
            }
            return Ok(());
        }
        let frame = session.list();
        let at = usize::try_from(args["index"].as_i64().unwrap_or(frame.active_index.get()))?;
        let tab = frame.pages.get(at).ok_or("No page at that index.")?;
        let request = PreviewPageRequest {
            session_id: session.id,
            page_id: tab.page_id.clone(),
        };
        if action == "close" {
            self.close(request).await?;
        } else {
            self.activate(request).await?;
        }
        Ok(())
    }
}

fn new_id() -> PreviewPageId {
    PreviewPageId::new(uuid::Uuid::now_v7().to_string()).expect("a page UUID")
}
