//! The agent tool group is scoped to one session's current page. Only the page's own
//! registered tools are dynamic. A provider that cannot re-list uses two fixed calls.

mod actions;
pub(crate) mod events;
pub(crate) mod network;
mod output;

use std::path::PathBuf;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use rmcp::model::{CallToolResult, ContentBlock, Tool};
use serde_json::{Map, Value, json};
use sidekicks_contracts::callback_tool::BROWSER_CALL_PAGE_TOOL;
use sidekicks_contracts::preview::page::{
    PreviewAddress, PreviewNavigationTarget, PreviewPage, PreviewPageId, PreviewPageListFrame,
    PreviewPageNavigateRequest, PreviewPageRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::working_folder::read_working_folder;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::cdp::{Connection, Page, Result, field};
use crate::host::{Browser, LivePages, OpenPage};
use crate::page_link::PageLink;
use crate::pages::{self, Session};
use crate::saves::output_folder;
use output::Output;

/// Reads the current page's own tools even if it registered them during the turn.
pub const BROWSER_LIST_PAGE_TOOLS: &str = "browser_list_page_tools";

/// Restore an outstanding debugger override even when the call that owns it is dropped.
struct Cleanup {
    connection: Arc<Connection>,
    session: String,
    method: &'static str,
    parameters: Option<Value>,
}

impl Cleanup {
    // A refused press or debugger override sends no release. Once admitted,
    // the matching release remains owed even if the answer never arrives.
    async fn with_release(
        page: &Page,
        session: &str,
        method: &'static str,
        press: Value,
        release: Value,
        admission: &Admission<'_>,
    ) -> Result<(Cleanup, Value)> {
        let mut cleanup = None;
        let result = page
            .connection
            .call_checked(Some(session), method, press, Some(admission), || {
                cleanup = Some(Cleanup {
                    connection: Arc::clone(&page.connection),
                    session: session.to_owned(),
                    method,
                    parameters: Some(release),
                });
                Ok(())
            })
            .await;
        match result {
            Ok(reply) => Ok((cleanup.expect("an accepted change owns its release"), reply)),
            Err(error) => {
                if let Some(guard) = cleanup {
                    guard.finish().await?;
                }
                Err(error)
            }
        }
    }

    fn new(page: &Page, session: String, method: &'static str, params: Value) -> Self {
        Self {
            connection: Arc::clone(&page.connection),
            session,
            method,
            parameters: Some(params),
        }
    }

    fn complete(mut self) {
        self.parameters = None;
    }

    // An accepted drop finishes the drag. A refused drop still owes dragCancel.
    async fn end(&mut self, params: Value, admission: Option<&Admission<'_>>) -> Result<Value> {
        self.connection
            .call_checked(Some(&self.session), self.method, params, admission, || {
                self.parameters = None;
                Ok(())
            })
            .await
    }

    // An explicit failure settles its release before giving up the page lock.
    // Drop only has to recover an abandoned future or unsubmitted release.
    async fn finish(mut self) -> Result<Value> {
        if let Some(params) = self.parameters.clone() {
            self.end(params, None).await
        } else {
            Ok(Value::Null)
        }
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

/// The browser resource a tool would act on.
pub enum ToolTarget {
    /// Network settings and tab creation or listing do not target an existing page.
    Session,
    /// Keep the original page until dispatch.
    Page(ToolSelection),
}

/// A call’s page and any specific registration, dialog or chooser offered before approval.
/// Receivers expire with the document or registration, even on same-name replacement.
#[derive(Clone)]
pub struct ToolSelection {
    pages: watch::Receiver<PreviewPageListFrame>,
    index: Option<i64>,
    selected: Option<(PreviewPageId, PreviewAddress)>,
    host: CancellationToken,
    needs_document: bool,
    document: Option<events::Document>,
    registration: Option<watch::Receiver<events::Registration>>,
}

impl ToolSelection {
    /// Preserve the tab selected by the original index, including an absent tab.
    pub fn page_id(&self) -> Option<&PreviewPageId> {
        self.selected.as_ref().map(|(id, _)| id)
    }

    /// Only the very same live registration or document can recover an approval.
    /// A released tab has no such proof, so each selection gets its own nonce.
    pub fn identity(&self) -> Uuid {
        self.registration
            .as_ref()
            .map(|held| held.borrow().identity)
            .or_else(|| self.document.as_ref().map(events::Document::identity))
            .unwrap_or_else(mint_uuid_v7)
    }

    /// Compare the original tab and document without taking the command lock.
    pub fn is_current(&self) -> bool {
        let frame = self.pages.borrow();
        let page = selected(&frame, self.index);
        let ready = if self.needs_document {
            page.is_some_and(|tab| events::Document::ready(tab, self.document.as_ref()))
        } else {
            self.document.as_ref().is_none_or(events::Document::current)
        };
        self.selected.as_ref().map(|(id, address)| (id, address))
            == page.map(|page| (&page.page_id, &page.address))
            && !self.host.is_cancelled()
            && ready
            && self
                .registration
                .as_ref()
                .is_none_or(|held| matches!(held.has_changed(), Ok(false)))
    }

    /// Wake a pending approval on a relevant change. Unrelated tab updates
    /// and title or zoom changes leave the original selection valid.
    pub async fn until_changed(mut self) {
        async fn changed<T>(held: &mut Option<watch::Receiver<T>>) {
            if let Some(held) = held {
                let _ = held.changed().await;
            } else {
                std::future::pending().await
            }
        }
        while self.is_current() {
            tokio::select! {
                result = self.pages.changed() => if result.is_err() { break; },
                () = self.host.cancelled() => break,
                () = async {
                    if let Some(document) = self.document.as_mut() {
                        document.changed().await;
                    } else {
                        std::future::pending().await
                    }
                } => break,
                () = changed(&mut self.registration) => break,
            }
        }
    }
}

/// The original caller, grant or selected target expired before dispatch.
#[derive(Debug, thiserror::Error)]
#[error("The browser call lost its original target or permission.")]
pub(crate) struct Expired;

// The native relay carries an admission error as the page link error's source.
fn expired(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<Expired>() || error.source().is_some_and(|source| source.is::<Expired>())
}

/// The approved caller and page checked at each independent dispatch.
pub struct Admission<'a> {
    target: Option<(&'a PreviewPageId, Uuid)>,
    restored: OnceLock<events::Document>,
    current: &'a (dyn Fn() -> bool + Send + Sync),
    cancel: &'a CancellationToken,
}

impl<'a> Admission<'a> {
    /// Keep the callback's original target and authority until actual dispatch.
    pub fn new(
        target: Option<(&'a PreviewPageId, Uuid)>,
        cancel: &'a CancellationToken,
        current: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> Self {
        Self {
            target,
            cancel,
            current,
            restored: OnceLock::new(),
        }
    }

    /// Bind a restored page before verifying its actual address.
    pub(crate) fn restored(&self, page: &Page) {
        self.restored.get_or_init(|| page.events().document());
    }

    /// Check the original grant and the actual attached frame before using the
    /// document or its history. Keep this same frame through later dispatches.
    pub(crate) fn check_document(&self, page: &Page, tab: &PreviewPage) -> Result<()> {
        self.restored(page);
        self.check()?;
        if !events::Document::ready(tab, self.restored.get()) {
            return Err(Expired.into());
        }
        Ok(())
    }

    /// Wake an unaccepted wait when this caller loses authority.
    pub(crate) async fn wait<T>(&self, wait: impl Future<Output = T>) -> Result<T> {
        let waiting = self.cancel.run_until_cancelled(wait);
        let result = if let Some(document) = self.restored.get() {
            let mut document = document.clone();
            tokio::select! {
                result = waiting => result,
                _ = document.changed() => None,
            }
        } else {
            waiting.await
        };
        result.ok_or_else(|| Expired.into())
    }

    /// Refuse a new effect after withdrawal or a change of target.
    pub(crate) fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled()
            || !(self.current)()
            || self
                .restored
                .get()
                .is_some_and(|document| !document.current())
        {
            return Err(Expired.into());
        }
        Ok(())
    }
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

fn page_tool(name: &str) -> bool {
    name != "browser_run_code_unsafe" && !builtins().any(|tool| tool.name == name)
}

fn page_tools(page: &Page, tab: &PreviewPage) -> Vec<Tool> {
    let events = page.events();
    let document = events.document();
    let tools = events.tools();
    if !events.available() || !events::Document::ready(tab, Some(&document)) {
        return Vec::new();
    }
    tools
        .into_iter()
        .filter(|tool| page_tool(&tool.name))
        .collect()
}

fn network_tool(name: &str) -> bool {
    matches!(
        name,
        "browser_route" | "browser_unroute" | "browser_route_list" | "browser_network_state_set"
    )
}

/// The discovery substitutes used when the provider cannot re-list page tools.
pub fn is_stand_in(name: &str) -> bool {
    matches!(name, BROWSER_LIST_PAGE_TOOLS | BROWSER_CALL_PAGE_TOOL)
}

fn tab_index(index: Option<&Value>) -> Result<Option<i64>> {
    let Some(index) = index else {
        return Ok(None);
    };
    let Some(index) = index
        .as_i64()
        .or_else(|| {
            index
                .as_f64()
                .and_then(|value| value.to_string().parse().ok())
        })
        .filter(|index| *index >= 0)
    else {
        return Err("Invalid tab index.".into());
    };
    Ok(Some(index))
}

fn selected(frame: &PreviewPageListFrame, index: Option<i64>) -> Option<&PreviewPage> {
    frame
        .pages
        .get(usize::try_from(index.unwrap_or(frame.active_index.get())).ok()?)
}

fn current(session: &Session) -> Option<PreviewPage> {
    selected(&session.updates.borrow(), None).cloned()
}

impl<L: PageLink + 'static> Browser<L> {
    /// Installs the daemon's list-changed signal once per machine.
    pub fn follow_tool_changes(&self, signal: Arc<dyn Fn(SessionId) + Send + Sync>) {
        self.inner.tools.changed.get_or_init(|| signal);
    }

    /// Attaches this page’s current session routes and dynamic-tool signal.
    pub(crate) async fn tool_events(
        &self,
        session: &Arc<Session>,
        page: &Page,
        host: CancellationToken,
    ) -> Result<()> {
        let weak = Arc::downgrade(&self.inner);
        let id = session.id;
        page.events().bind(
            host,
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

    /// Bind approval to the tab and registration named at resolution. Session-wide
    /// actions need only their caller. Absent tools return None. Failed reads propagate.
    pub async fn select_tool(
        &self,
        id: SessionId,
        mode: PageTools,
        name: &str,
        args: Option<&Map<String, Value>>,
    ) -> Result<Option<ToolTarget>> {
        let argument = |key: &str| args.and_then(|args| args.get(key));
        let builtin = builtins().any(|tool| tool.name == name);
        if name == "browser_run_code_unsafe"
            || (builtin && is_stand_in(name) && mode != PageTools::StandIns)
            || (!builtin && mode == PageTools::StandIns)
        {
            return Ok(None);
        }
        let index = if matches!(name, "browser_tabs" | "browser_close") {
            tab_index(argument("index"))?
        } else {
            None
        };
        if network_tool(name)
            || (name == "browser_tabs"
                && matches!(
                    argument("action").and_then(Value::as_str),
                    Some("new" | "list")
                ))
        {
            return Ok(Some(ToolTarget::Session));
        }
        let dynamic = if name == BROWSER_CALL_PAGE_TOOL {
            argument("name").and_then(Value::as_str)
        } else {
            (!builtin).then_some(name)
        };
        let session = self.inner.pages.session(id).await?;
        let pages = session.updates.subscribe();
        let tab = selected(&pages.borrow(), index)
            .map(|page| (page.page_id.clone(), page.address.clone()));
        let link = &self.inner.relay.link;
        let host = link.page_lifetime(link.transport_id())?;
        let events = tab
            .as_ref()
            .and_then(|(id, _)| lock(&session.documents).get(id)?.upgrade())
            .filter(|events| events.available());
        let registration = if let Some(name) = dynamic {
            if !page_tool(name) {
                return Ok(None);
            }
            let Some(registration) = events.as_ref().and_then(|events| events.registration(name))
            else {
                return Ok(None);
            };
            Some(registration)
        } else {
            events::Modal::for_tool(name).and_then(|modal| modal.opening(events.as_ref()?))
        };
        let selection = ToolSelection {
            // A failed page can still be closed or navigated to an explicit URL.
            needs_document: !matches!(name, "browser_tabs" | "browser_close" | "browser_navigate"),
            pages,
            host,
            index,
            selected: tab,
            document: events.map(|events| events.document()),
            registration,
        };
        if dynamic.is_some() && !selection.is_current() {
            return Ok(None);
        }
        Ok(Some(ToolTarget::Page(selection)))
    }

    /// Lists the built-ins and, where supported, the active page's dynamic tools.
    pub async fn list_tools(&self, session: SessionId, mode: PageTools) -> Result<Vec<Tool>> {
        let mut tools: Vec<_> = builtins()
            .filter(|tool| mode == PageTools::StandIns || !is_stand_in(tool.name.as_ref()))
            .cloned()
            .collect();
        if mode == PageTools::Direct {
            let session = self.inner.pages.session(session).await?;
            let live = session.live.lock().await;
            if let Some(tab) = current(&session)
                && let Some(view) = live.get(&tab.page_id)
            {
                tools.extend(page_tools(&view.page, &tab));
            }
        }
        Ok(tools)
    }

    /// Run an approved tool with its original target and a bounded wait. An expired
    /// admission returns None. Browser failures keep their MCP error result.
    pub async fn call_tool(
        &self,
        session: SessionId,
        mode: PageTools,
        name: &str,
        arguments: Map<String, Value>,
        admission: Admission<'_>,
    ) -> Option<CallToolResult> {
        let timeout = Duration::from_secs(60);
        let execute = self.execute(session, mode, name, Value::Object(arguments), &admission);
        let message = match tokio::time::timeout(timeout, execute).await {
            Ok(Ok(content)) => return Some(CallToolResult::success(content)),
            Ok(Err(error)) if expired(error.as_ref()) => return None,
            Ok(Err(error)) => error.to_string(),
            Err(_) => "The browser call timed out.".to_owned(),
        };
        Some(CallToolResult::error(vec![ContentBlock::text(format!(
            "### Error\n{message}"
        ))]))
    }

    async fn execute(
        &self,
        id: SessionId,
        mode: PageTools,
        name: &str,
        args: Value,
        admission: &Admission<'_>,
    ) -> Result<Vec<ContentBlock>> {
        let builtin = TOOLS.iter().find(|builtin| builtin.tool.name == name);
        if let Some(builtin) = builtin {
            if is_stand_in(name) && mode != PageTools::StandIns {
                return Err("No such browser tool.".into());
            }
            if let Err(error) = builtin.check.validate(&args) {
                return Err(format!("Invalid arguments for tool \"{name}\":\n✖ {error}").into());
            }
        } else if mode == PageTools::StandIns {
            return Err("No such browser tool.".into());
        }

        let session = self.inner.pages.session(id).await?;
        let mut live = admission.wait(session.live.lock()).await?;
        admission.check()?;
        if let Some((tab, _)) = admission.target {
            self.retire_stale(&session, &mut live, tab).await?;
            admission.check()?;
        }
        // A formerly released tab could have acquired a new document during
        // approval. Only this call's own restore may supply its missing handle.
        let modal = events::Modal::for_tool(name);
        if builtin.is_some()
            && name != BROWSER_CALL_PAGE_TOOL
            && modal.is_none()
            && let Some((tab, target)) = admission.target
            && let Some(view) = live.get(tab)
            && view.page.events().document().identity() != target
        {
            return Err(Expired.into());
        }
        let mut output = Output::new(output_folder(&self.inner.tools.data_folder, id));
        if network_tool(name) {
            output.result(
                session
                    .network
                    .change(&live, name, &args, admission)
                    .await?,
            );
            return Ok(output.finish());
        }
        if name == "browser_tabs" || name == "browser_close" {
            self.tabs(&session, &mut live, name, &args, admission)
                .await?;
            output.tabs(&session);
            return Ok(output.finish());
        }
        if name == "browser_navigate" {
            let url = pages::address(field(&args, "url")?)?;
            let page_id = current(&session).map_or_else(pages::new_id, |tab| tab.page_id);
            let loaded = self
                .load_held(&session, &mut live, page_id, url, OpenPage::Tool(admission))
                .await?;
            output.code(format_args!(
                "await page.goto({});",
                output::quoted(loaded.address.as_str())
            ));
        } else if name == "browser_navigate_back" {
            let tab = current(&session).ok_or("No page is open.")?;
            self.navigate_held(
                &session,
                &mut live,
                PreviewPageNavigateRequest {
                    session_id: id,
                    page_id: tab.page_id,
                    to: PreviewNavigationTarget::Back {},
                },
                Some(admission),
            )
            .await?;
            output.code("await page.goBack();");
        }
        let mut tab = current(&session).ok_or("No page is open. Open a web address first.")?;
        // A completed navigation owns its title and address. Its old approval
        // does not entitle us to inspect the contents of a new document.
        if matches!(name, "browser_navigate" | "browser_navigate_back")
            && admission.check().is_err()
        {
            output.page(&tab);
            return Ok(output.finish());
        }
        let page = self
            .ensure(&session, &mut live, &tab, None, false, Some(admission))
            .await?;
        if let Err(expired) = admission.check_document(page, &tab) {
            if output.acted() {
                output.page(&tab);
                return Ok(output.finish());
            }
            return Err(expired);
        }
        let action = page.input_owner().begin();
        let events = page.events();
        let _answered;
        match name {
            BROWSER_LIST_PAGE_TOOLS => {
                output.result(serde_json::to_string_pretty(&page_tools(page, &tab))?);
            }
            BROWSER_CALL_PAGE_TOOL => {
                let name = field(&args, "name")?;
                let input = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
                output.result(events.invoke(page, name, &input, admission).await?);
            }
            _ if builtin.is_none() => {
                output.result(events.invoke(page, name, &args, admission).await?)
            }
            "browser_console_messages" => {
                output
                    .text_or_file(&args, events.messages(field(&args, "level")?))
                    .await?;
            }
            "browser_network_requests" => {
                output.text_or_file(&args, events.requests(&args)?).await?;
            }
            "browser_network_request" => {
                output
                    .text_or_file(&args, events.request(page, &args, admission).await?)
                    .await?;
            }
            "browser_resize" => {
                let size = |value: &Value| {
                    value
                        .as_u64()
                        .and_then(|v| u32::try_from(v).ok())
                        .filter(|v| *v > 0)
                };
                let width = size(&args["width"]).ok_or("Width must be positive.")?;
                let height = size(&args["height"]).ok_or("Height must be positive.")?;
                page.commands(Some(admission))
                    .resize(width, height, tab.zoom_factor)
                    .await?;
                output.code(format_args!(
                    "await page.setViewportSize({{ width: {width}, height: {height} }});"
                ));
            }
            "browser_take_screenshot" => output.screenshot(page, &args, admission).await?,
            "browser_wait_for" => actions::wait(page, &args, admission, &mut output).await?,
            "browser_evaluate" => {
                output
                    .text_or_file(&args, actions::evaluate(page, &args, admission).await?)
                    .await?;
            }
            "browser_find" => {
                output
                    .text_or_file(
                        &args,
                        actions::find(&page.commands(Some(admission)), &args).await?,
                    )
                    .await?;
            }
            "browser_snapshot" | "browser_navigate" | "browser_navigate_back" => {}
            _ => {
                let paths = if args["paths"].is_array() {
                    admission.wait(self.uploads(id, &args["paths"])).await??
                } else {
                    Vec::new()
                };
                admission.check()?;
                if let Some(modal) = modal {
                    _answered = modal
                        .answer(page, &args, &paths, admission, &mut output)
                        .await?;
                } else {
                    let intercept = if page.headless.is_none()
                        && matches!(name, "browser_click" | "browser_press_key" | "browser_type")
                    {
                        Some(
                            Cleanup::with_release(
                                page,
                                &page.session,
                                "Page.setInterceptFileChooserDialog",
                                json!({"enabled":true}),
                                json!({"enabled":false}),
                                admission,
                            )
                            .await?,
                        )
                    } else {
                        None
                    };
                    let action = actions::perform(page, name, &args, &paths, admission).await;
                    if let Some((guard, _)) = intercept {
                        guard.finish().await?;
                    }
                    output.code(action?);
                }
            }
        }
        if name == "browser_snapshot" || output.acted() {
            let read = async {
                if output.acted() {
                    admission
                        .wait(tokio::time::sleep(Duration::from_millis(500)))
                        .await?;
                }
                admission.check()?;
                if let Some(modal) = events.modal() {
                    output.modal(&modal);
                } else {
                    let commands = page.commands(Some(admission));
                    commands.refresh(&mut tab, None).await?;
                    output.page(&tab);
                    output
                        .snapshot(&commands, &args, name == "browser_snapshot")
                        .await?;
                }
                Ok::<_, sidekicks_workflow::engine::ports::PortError>(())
            }
            .await;
            if let Err(error) = read
                && (!output.acted() || !expired(error.as_ref()))
            {
                return Err(error);
            }
        }
        let pending = action.pending();
        let lifetime = page.connection.lifetime();
        drop(live);
        for file in pending {
            tokio::select! {
                result = file => match result {
                    Ok(path) => output.result(format_args!("Downloaded file saved to {}", path.display())),
                    Err(_) => output.result("The download didn't complete."),
                },
                () = admission.cancel.cancelled() => return Err(Expired.into()),
                () = lifetime.cancelled() => {
                    output.result("The browser closed before confirming the download.");
                    break;
                }
            }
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

    async fn tabs(
        &self,
        session: &Arc<Session>,
        live: &mut LivePages,
        name: &str,
        args: &Value,
        admission: &Admission<'_>,
    ) -> Result<()> {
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
                self.load_held(
                    session,
                    live,
                    pages::new_id(),
                    pages::address(url)?,
                    OpenPage::Tool(admission),
                )
                .await?;
            } else {
                self.blank(session, live, pages::new_id(), admission)
                    .await?;
            }
            return Ok(());
        }
        let (tab, _) = admission.target.ok_or("No page at that index.")?;
        let request = PreviewPageRequest {
            session_id: session.id,
            page_id: tab.clone(),
        };
        if action == "close" {
            self.close_tab_held(session, live, request, None, Some(admission))
                .await?;
        } else {
            self.activate_held(session, live, request, Some(admission))
                .await?;
        }
        Ok(())
    }
}
