//! Only read the bounded transcript a tool asked for. Paused requests and tool replies are
//! dispatched as they arrive, separately from reads holding the session's tab lock.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use rmcp::model::Tool;
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::framing::MAX_ONE_ATTACHMENT_BYTES;
use sidekicks_contracts::preview::page::{
    PreviewAddress, PreviewImageMediaType, PreviewPage, PreviewPageLoadState,
};
use sidekicks_contracts::web_address::web_address_fault;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Semaphore, broadcast, watch};
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use super::network::Settings;
use crate::cdp::{Connection, Page, Result, field};
use crate::pages::public_address;

const RECORD_LIMIT: usize = 500;
/// Each debugger record keeps at most this many characters per text field.
pub(crate) const TEXT_LIMIT: usize = 4096;

// A debugger can still show its previous document after the directory has
// committed a new destination. Keep the observed address with the approval nonce.
struct MainFrame {
    id: Option<String>,
    address: Option<PreviewAddress>,
    unreachable: Option<PreviewAddress>,
    identity: Uuid,
}

impl MainFrame {
    fn observed(id: &str, frame: &Value) -> Self {
        Self {
            id: Some(id.to_owned()),
            address: displayed_address(frame),
            unreachable: frame["unreachableUrl"]
                .as_str()
                .and_then(|text| Url::parse(text).ok())
                .filter(|url| web_address_fault(url).is_none())
                .and_then(|url| public_address(url).ok()),
            identity: mint_uuid_v7(),
        }
    }
}

fn displayed_address(frame: &Value) -> Option<PreviewAddress> {
    // Page.Frame reports the fragment separately. Same-document navigation
    // reports the full URL. Both use the page directory's credential removal.
    let mut url = Url::parse(frame["url"].as_str()?).ok()?;
    if let Some(fragment) = frame["urlFragment"].as_str() {
        url.set_fragment(Some(fragment.strip_prefix('#')?));
    }
    public_address(url).ok()
}

/// The selected document and the debugger that can still speak for it.
#[derive(Clone)]
pub(crate) struct Document {
    version: watch::Receiver<MainFrame>,
    closed: CancellationToken,
}

impl Document {
    pub(super) fn identity(&self) -> Uuid {
        self.version.borrow().identity
    }

    /// A released tab can be selected before restoration. Once attached, the
    /// selected document must show the committed address, including redirects.
    pub(crate) fn ready(tab: &PreviewPage, document: Option<&Self>) -> bool {
        matches!(tab.load_state, PreviewPageLoadState::Loaded {})
            && document.is_none_or(|document| {
                document.version.borrow().address.as_ref() == Some(&tab.address)
                    && document.current()
            })
    }

    /// The original debugger is still presenting the same document.
    pub(crate) fn current(&self) -> bool {
        !self.closed.is_cancelled() && matches!(self.version.has_changed(), Ok(false))
    }

    pub(super) async fn changed(&mut self) {
        tokio::select! {
            _ = self.version.changed() => {}
            () = self.closed.cancelled() => {}
        }
    }
}

/// Session observers are absent on isolated storage and sign-in targets.
pub(crate) struct Observers {
    /// Ends when the page host changes.
    pub(super) host: CancellationToken,
    /// Network policy shared across this session's targets.
    pub(super) settings: Arc<Settings>,
    /// Notifies tools/list readers.
    pub(super) changed: Box<dyn Fn() + Send + Sync>,
}

/// One registration or modal opening, including its owning debugger session.
pub(super) struct Registration {
    /// Included in approval recovery so a later opening needs a fresh grant.
    pub(super) identity: Uuid,
    session: String,
    params: Value,
}

impl Registration {
    fn open(session: &str, params: Value) -> watch::Sender<Self> {
        watch::channel(Self {
            identity: mint_uuid_v7(),
            session: session.to_owned(),
            params,
        })
        .0
    }

    fn check(&self, admission: &super::Admission<'_>) -> Result<()> {
        if admission.target.map(|(_, identity)| identity) == Some(self.identity) {
            Ok(())
        } else {
            Err(super::Expired.into())
        }
    }

    fn renew(&mut self) {
        self.identity = mint_uuid_v7();
    }
}

/// A modal remains selectable until the debugger accepts an answer or the opening expires.
type Opening = Mutex<Option<watch::Sender<Registration>>>;

/// Each answer tool handles one kind of opening.
#[derive(Clone, Copy)]
pub(super) enum Modal {
    Dialog,
    Chooser,
}

impl Modal {
    /// The registration to capture before seeking approval.
    pub(super) fn for_tool(name: &str) -> Option<Self> {
        match name {
            "browser_handle_dialog" => Some(Self::Dialog),
            "browser_file_upload" => Some(Self::Chooser),
            _ => None,
        }
    }

    fn slot(self, events: &Events) -> &Opening {
        match self {
            Self::Dialog => &events.dialog,
            Self::Chooser => &events.chooser,
        }
    }

    /// Subscribe without consuming this opening.
    pub(super) fn opening(self, events: &Events) -> Option<watch::Receiver<Registration>> {
        lock(self.slot(events))
            .as_ref()
            .map(watch::Sender::subscribe)
    }

    /// Take only the exact opening at the transport's acceptance point. Keep its
    /// watcher alive for the accepted call's result while holding the tab lock.
    pub(super) async fn answer(
        self,
        page: &Page,
        args: &Value,
        uploads: super::uploads::Uploads,
        admission: &super::Admission<'_>,
        output: &mut super::Output,
    ) -> Result<watch::Sender<Registration>> {
        let events = page.events();
        let slot = self.slot(events);
        let opening = self.opening(events).ok_or(match self {
            Self::Dialog => "No dialog visible",
            Self::Chooser => "No file chooser visible",
        })?;
        let staged = !uploads.copies.is_empty();
        let (session, identity, method, params, accept) = {
            let held = opening.borrow();
            held.check(admission)?;
            let (method, params) = match self {
                Self::Dialog => ("Page.handleJavaScriptDialog", args.clone()),
                Self::Chooser => {
                    let node = held.params["backendNodeId"]
                        .as_u64()
                        .ok_or("The chooser has no file input.")?;
                    (
                        "DOM.setFileInputFiles",
                        json!({"files":uploads.paths, "backendNodeId":node}),
                    )
                }
            };
            let accept = page
                .input_owner()
                .files
                .retain_on_accept(held.params["frameId"].as_str(), uploads.copies)?;
            (held.session.clone(), held.identity, method, params, accept)
        };
        let mut answered = None;
        page.connection
            .call_checked(Some(&session), method, params, Some(admission), || {
                let mut pending = lock(slot);
                if pending
                    .as_ref()
                    .is_none_or(|entry| entry.borrow().identity != identity)
                {
                    return Err(super::Expired.into());
                }
                accept()?;
                answered = pending.take();
                Ok(())
            })
            .await?;
        match self {
            Self::Dialog => {
                if args["accept"] == true {
                    output.code("await dialog.accept();");
                } else {
                    output.code("await dialog.dismiss();");
                }
            }
            Self::Chooser => output.code(format_args!(
                "await fileChooser.setFiles({});",
                if staged {
                    args["paths"].to_string()
                } else {
                    serde_json::to_string(&uploads.paths)?
                }
            )),
        }
        Ok(answered.expect("an accepted answer owns its opening"))
    }
}

/// One page's bounded record of console, dialog, network and dynamic tool events.
pub(crate) struct Events {
    /// Frame and origin evidence lives with the document, independently of the UI observer.
    pub(crate) snapshots: Arc<crate::snapshot::Snapshots>,
    /// The same service debugger owns one picture for all current viewers.
    pub(crate) cast: Arc<crate::screencast::Cast>,
    connection: Weak<Connection>,
    closed: CancellationToken,
    session: String,
    observers: Option<Observers>,
    paused: Arc<Semaphore>,
    tools: Mutex<BTreeMap<String, Vec<watch::Sender<Registration>>>>,
    document: watch::Sender<MainFrame>,
    // Starting a provisional load does not by itself replace the committed document.
    loading: AtomicBool,
    replies: broadcast::Sender<(String, Value)>,
    drag: broadcast::Sender<Value>,
    console: Mutex<VecDeque<(String, String)>>,
    requests: Mutex<VecDeque<Request>>,
    dialog: Opening,
    chooser: Opening,
}

struct Request {
    id: String,
    method: String,
    url: String,
    kind: String,
    status: String,
    headers: String,
    response_headers: String,
    document: Option<Uuid>,
    image: Option<Image>,
}

// Track size only. The browser owns the bytes until a page explicitly names the icon.
struct Image {
    media: PreviewImageMediaType,
    bytes: u64,
    complete: bool,
}

impl Events {
    /// A weak connection keeps an ended target from holding its browser open.
    pub(crate) fn new(
        connection: &Arc<Connection>,
        session: String,
        observers: Option<Observers>,
    ) -> Self {
        Self {
            snapshots: Arc::new(crate::snapshot::Snapshots::new(
                &session,
                observers.as_ref().map(|bound| &bound.host),
            )),
            cast: Arc::new(crate::screencast::Cast::new(connection, session.clone())),
            connection: Arc::downgrade(connection),
            closed: connection.lifetime(),
            session,
            observers,
            paused: Arc::new(Semaphore::new(128)),
            tools: Mutex::default(),
            document: watch::channel(MainFrame {
                id: None,
                address: None,
                unreachable: None,
                identity: mint_uuid_v7(),
            })
            .0,
            loading: AtomicBool::new(false),
            replies: broadcast::channel(8).0,
            drag: broadcast::channel(1).0,
            console: Mutex::default(),
            requests: Mutex::default(),
            dialog: Mutex::default(),
            chooser: Mutex::default(),
        }
    }

    /// Configure each flattened debugger before releasing its scripts.
    pub(crate) async fn initialize(&self, connection: &Connection, session: &str) -> Result<()> {
        if self.observers.is_some()
            && let Err(error) = connection
                .call(Some(session), "WebMCP.enable", json!({}))
                .await
        {
            tracing::debug!(
                error = error.as_ref(),
                "This Chromium does not report page tools"
            );
        }
        self.install_network(connection, session).await
    }

    /// Workers share the page's network policy without registering page tools.
    /// Only unbound utility targets have no policy to install.
    pub(crate) async fn install_network(
        &self,
        connection: &Connection,
        session: &str,
    ) -> Result<()> {
        let child = self.session != session;
        if let Some(observers) = &self.observers {
            return observers
                .settings
                .initialize(connection, session, child)
                .await;
        }
        if child {
            connection.mark_waiting_for_policy(session)?;
            connection.resume_child(session).await?;
        }
        Ok(())
    }

    /// Seed a rejoined or new debugger from the frame tree. Refuse a missing frame ID.
    pub(crate) fn initial_frame(&self, frame: &Value) -> Result<()> {
        let id = field(frame, "id")?;
        self.document.send_if_modified(|current| {
            if current.id.is_some() {
                return false;
            }
            *current = MainFrame::observed(id, frame);
            true
        });
        Ok(())
    }

    /// A dead debugger or superseded browser does not offer any current page tools.
    pub(crate) fn available(&self) -> bool {
        !self.closed.is_cancelled()
            && self
                .observers
                .as_ref()
                .is_some_and(|bound| !bound.host.is_cancelled())
    }

    /// Let the storage journal outlive tool access without holding a target open.
    pub(crate) fn debugger(&self) -> (Weak<Connection>, String) {
        (self.connection.clone(), self.session.clone())
    }

    /// Only a complete, bounded image in the current main document can supply an icon.
    pub(crate) fn icon_response(&self, urls: &[Value]) -> Option<(String, PreviewImageMediaType)> {
        let document = self.document.borrow().identity;
        let requests = lock(&self.requests);
        requests.iter().rev().find_map(|request| {
            let image = request.image.as_ref()?;
            (image.complete
                && request.document == Some(document)
                && urls
                    .iter()
                    .any(|url| url.as_str() == Some(request.url.as_str())))
            .then(|| (request.id.clone(), image.media.clone()))
        })
    }

    /// A registration may have arrived before the active tab finished loading.
    pub(crate) fn readiness_changed(&self) {
        if !lock(&self.tools).is_empty() {
            self.tools_changed();
        }
    }

    fn tools_changed(&self) {
        if let Some(session) = self.observers.as_ref() {
            (session.changed)();
        }
    }

    /// Chromium can commit an error document in place of the requested address.
    pub(crate) fn load_state(&self) -> (PreviewPageLoadState, Option<PreviewAddress>) {
        let frame = self.document.borrow();
        let state = if self.loading.load(Ordering::Acquire) {
            PreviewPageLoadState::Loading { progress: None }
        } else if frame.unreachable.is_some() {
            PreviewPageLoadState::Failed {}
        } else {
            PreviewPageLoadState::Loaded {}
        };
        (state, frame.unreachable.clone())
    }

    /// Records one event and tells the page observer when the tab needs a refresh.
    pub(crate) fn observe(&self, session: &str, method: &str, params: Value) -> Result<bool> {
        match method {
            "Page.screencastFrame" if self.session == session => {
                self.cast.frame(&params, self.snapshots.view_generation())?;
            }
            "WebMCP.toolsAdded" | "WebMCP.toolsRemoved" => {
                let mut changed = false;
                {
                    let mut tools = lock(&self.tools);
                    for tool in params["tools"].as_array().into_iter().flatten() {
                        let name = field(tool, "name")?;
                        let frame = field(tool, "frameId")?;
                        if method == "WebMCP.toolsAdded" {
                            let entries = tools.entry(name.to_owned()).or_default();
                            // The most recent frame wins. Replacing a registration in
                            // that frame retires it. Shadowed frames remain discoverable,
                            // but an approval from before shadowing cannot be reused.
                            entries.retain(|entry| entry.borrow().params["frameId"] != frame);
                            if let Some(previous) = entries.last() {
                                previous.send_modify(Registration::renew);
                            }
                            entries.push(Registration::open(session, tool.clone()));
                            changed = true;
                        } else if let Some(entries) = tools.get_mut(name) {
                            let removed = |entry: &watch::Sender<Registration>| {
                                let held = entry.borrow();
                                held.session == session
                                    && held.params["frameId"] == frame
                                    && held.params["toolId"] == tool["toolId"]
                            };
                            changed |= entries.last().is_some_and(removed);
                            entries.retain(|entry| !removed(entry));
                            if entries.is_empty() {
                                tools.remove(name);
                            }
                        }
                    }
                }
                if changed {
                    self.tools_changed();
                }
            }
            "WebMCP.toolResponded" => {
                drop(self.replies.send((session.to_owned(), params)));
            }
            "Input.dragIntercepted" if session == self.session => {
                drop(self.drag.send(params));
            }
            "Page.javascriptDialogOpening" => {
                *lock(&self.dialog) = Some(Registration::open(session, params));
            }
            "Page.javascriptDialogClosed" => {
                lock(&self.dialog).take_if(|entry| {
                    let held = entry.borrow();
                    held.session == session && held.params["frameId"] == params["frameId"]
                });
            }
            // Native picker requests intercepted by Chromium have no file input to answer.
            "Page.fileChooserOpened" if params["backendNodeId"].is_u64() => {
                *lock(&self.chooser) = Some(Registration::open(session, params));
            }
            "Page.frameStartedLoading" | "Page.frameStoppedLoading"
                if self.session == session
                    && self.document.borrow().id.as_deref() == Some(field(&params, "frameId")?) =>
            {
                self.loading
                    .store(method == "Page.frameStartedLoading", Ordering::Release);
                return Ok(true);
            }
            "Page.loadEventFired" if self.session == session => {
                self.loading.store(false, Ordering::Release);
                return Ok(true);
            }
            "Page.frameNavigated"
                if self.session == session && params["frame"].get("parentId").is_none() =>
            {
                lock(&self.console).clear();
                let frame = &params["frame"];
                self.forget_document(field(frame, "id")?, Some(frame));
            }
            "Page.navigatedWithinDocument" => {
                // History API and fragment changes precede the serialized history refresh.
                // Keep registrations but a new approval must cover the changed URL.
                let frame = field(&params, "frameId")?;
                let tools = lock(&self.tools);
                let dialog = lock(&self.dialog);
                let chooser = lock(&self.chooser);
                let main = self.session == session
                    && self.document.send_if_modified(|current| {
                        if current.id.as_deref() != Some(frame) {
                            return false;
                        }
                        *current = MainFrame::observed(frame, &params);
                        true
                    });
                for target in tools
                    .values()
                    .flatten()
                    .chain(dialog.iter())
                    .chain(chooser.iter())
                {
                    target.send_if_modified(|entry| {
                        if main || entry.params["frameId"] == frame {
                            entry.renew();
                            true
                        } else {
                            false
                        }
                    });
                }
            }
            "Page.frameNavigated" => self.forget_document(field(&params["frame"], "id")?, None),
            "Page.frameDetached" => self.forget_document(field(&params, "frameId")?, None),
            "Target.detachedFromTarget" => {
                let child = field(&params, "sessionId")?;
                self.forget(None, |entry| entry.session == child);
            }
            "Runtime.consoleAPICalled" | "Runtime.exceptionThrown" => {
                let mut console = lock(&self.console);
                if console.len() == RECORD_LIMIT {
                    console.pop_front();
                }
                let level = params["type"].as_str().unwrap_or("error");
                let text = if let Some(args) = params["args"].as_array() {
                    args.iter()
                        .map(|arg| {
                            arg["value"]
                                .as_str()
                                .or_else(|| arg["description"].as_str())
                                .map_or_else(|| arg["value"].to_string(), ToOwned::to_owned)
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    params["exceptionDetails"]["exception"]["description"]
                        .as_str()
                        .unwrap_or("Uncaught exception")
                        .to_owned()
                };
                console.push_back((level.to_owned(), text.chars().take(TEXT_LIMIT).collect()));
            }
            "Network.requestWillBeSent" => {
                let mut requests = lock(&self.requests);
                if requests.len() == RECORD_LIMIT {
                    requests.pop_front();
                }
                let request = &params["request"];
                let frame = self.document.borrow();
                let url = field(request, "url")?;
                let main = self.session == session
                    && frame.id.is_some()
                    && frame.id.as_deref() == params["frameId"].as_str()
                    && url.len() <= TEXT_LIMIT;
                requests.push_back(Request {
                    document: main.then_some(frame.identity),
                    image: None,
                    id: field(&params, "requestId")?.to_owned(),
                    method: field(request, "method")?.to_owned(),
                    url: url.chars().take(TEXT_LIMIT).collect(),
                    kind: params["type"].as_str().unwrap_or_default().to_owned(),
                    status: String::new(),
                    response_headers: String::new(),
                    headers: request["headers"]
                        .to_string()
                        .chars()
                        .take(TEXT_LIMIT)
                        .collect(),
                });
            }
            "Network.responseReceived" | "Network.loadingFailed" => {
                let id = field(&params, "requestId")?;
                if let Some(request) = lock(&self.requests)
                    .iter_mut()
                    .rev()
                    .find(|request| request.id == id)
                {
                    if self.session == session
                        && request.document.is_some()
                        && matches!(request.kind.as_str(), "Image" | "Other")
                        && params["response"]["status"]
                            .as_f64()
                            .is_some_and(|status| (200.0..300.0).contains(&status))
                        && let Ok(media) =
                            serde_json::from_value(params["response"]["mimeType"].clone())
                    {
                        request.image = Some(Image {
                            media,
                            bytes: 0,
                            complete: false,
                        });
                    }
                    request.response_headers = params["response"]["headers"]
                        .to_string()
                        .chars()
                        .take(TEXT_LIMIT)
                        .collect();
                    request.status = if let Some(error) = params["errorText"].as_str() {
                        error.to_owned()
                    } else {
                        format!(
                            "{} {}",
                            params["response"]["status"],
                            params["response"]["statusText"]
                                .as_str()
                                .unwrap_or_default()
                        )
                    };
                }
            }
            "Network.dataReceived" | "Network.loadingFinished" if session == self.session => {
                let id = field(&params, "requestId")?;
                if let Some(request) = lock(&self.requests)
                    .iter_mut()
                    .rev()
                    .find(|request| request.id == id)
                    && let Some(image) = &mut request.image
                {
                    if method == "Network.dataReceived" {
                        image.bytes = image
                            .bytes
                            .saturating_add(params["dataLength"].as_u64().unwrap_or(u64::MAX));
                    } else {
                        image.complete =
                            image.bytes > 0 && image.bytes <= MAX_ONE_ATTACHMENT_BYTES as u64;
                        return Ok(image.complete
                            && (request.kind == "Other" || request.url.ends_with("/favicon.ico")));
                    }
                }
            }
            "Fetch.requestPaused" => {
                let connection = self.connection.upgrade().ok_or("The page closed.")?;
                let settings = self.observers.as_ref().map(|observers| &observers.settings);
                let (method, parameters) = super::network::answer(settings, &params)?;
                let permit = Arc::clone(&self.paused).try_acquire_owned()?;
                let session = session.to_owned();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = connection.call(Some(&session), method, parameters).await {
                        tracing::warn!(
                            error = error.as_ref(),
                            "Couldn't answer a paused page request"
                        );
                    }
                });
            }
            _ => {}
        }
        Ok(false)
    }

    fn forget_document(&self, id: &str, main: Option<&Value>) {
        self.forget(main.map(|frame| MainFrame::observed(id, frame)), |entry| {
            main.is_some() || entry.params["frameId"] == id
        });
    }

    fn forget(&self, main: Option<MainFrame>, removed: impl Fn(&Registration) -> bool) {
        let mut changed = false;
        {
            // Publish the new document together with the retirement of its old
            // registrations. No selection can subscribe to an old one afterward.
            let mut tools = lock(&self.tools);
            let mut dialog = lock(&self.dialog);
            let mut chooser = lock(&self.chooser);
            if let Some(frame) = main {
                self.document.send_replace(frame);
            }
            tools.retain(|_, entries| {
                changed |= entries.last().is_some_and(|entry| removed(&entry.borrow()));
                entries.retain(|entry| !removed(&entry.borrow()));
                !entries.is_empty()
            });
            for opening in [&mut dialog, &mut chooser] {
                drop(opening.take_if(|entry| removed(&entry.borrow())));
            }
        }
        if changed {
            self.tools_changed();
        }
    }

    /// Only the movement that enabled drag interception listens for this payload.
    pub(super) fn intercepted_drag(&self) -> broadcast::Receiver<Value> {
        self.drag.subscribe()
    }

    /// Pin the current main document for a read or an approved action.
    pub(crate) fn document(&self) -> Document {
        Document {
            version: self.document.subscribe(),
            closed: self.closed.clone(),
        }
    }

    pub(super) fn registration(&self, name: &str) -> Option<watch::Receiver<Registration>> {
        lock(&self.tools)
            .get(name)?
            .last()
            .map(watch::Sender::subscribe)
    }

    pub(super) fn tools(&self) -> Vec<Tool> {
        lock(&self.tools)
            .values()
            .filter_map(|entry| {
                let entry = &entry.last()?.borrow().params;
                let name = entry["name"].as_str()?;
                let schema = entry["inputSchema"]
                    .as_object()
                    .cloned()
                    .unwrap_or_else(|| {
                        serde_json::Map::from_iter([("type".to_owned(), "object".into())])
                    });
                Some(Tool::new(
                    name.to_owned(),
                    entry["description"].as_str()?.to_owned(),
                    Arc::new(schema),
                ))
            })
            .collect()
    }

    pub(super) async fn invoke(
        &self,
        page: &Page,
        name: &str,
        input: &Value,
        admission: &super::Admission<'_>,
    ) -> Result<String> {
        let registration = self.registration(name).ok_or(super::Expired)?;
        let (session, params) = {
            let held = registration.borrow();
            held.check(admission)?;
            let tool = &held.params;
            let mut params = json!({"frameId":field(tool, "frameId")?, "input":input});
            if tool.get("toolId").is_some() {
                params["toolId"] = field(tool, "toolId")?.into();
            } else {
                // The bundled browser accepts a frame and name only. Never retry
                // an ID-based call by name after a registration changes.
                params["toolName"] = name.into();
            }
            (held.session.clone(), params)
        };
        let mut replies = self.replies.subscribe();
        let invocation = page
            .commands(Some(admission))
            .call(Some(&session), "WebMCP.invokeTool", params)
            .await?;
        let id = field(&invocation, "invocationId")?;
        let cleanup = super::Cleanup::new(
            page,
            session,
            "WebMCP.cancelInvocation",
            json!({"invocationId":id}),
        );
        loop {
            let (source, reply) = replies.recv().await?;
            if source != cleanup.session || reply["invocationId"] != id {
                continue;
            }
            cleanup.complete();
            if reply["status"] != "Completed" {
                return Err(reply["errorText"]
                    .as_str()
                    .unwrap_or("Page tool failed.")
                    .to_owned()
                    .into());
            }
            return Ok(reply["output"]
                .as_str()
                .map_or_else(|| reply["output"].to_string(), ToOwned::to_owned));
        }
    }

    /// Describe the pending dialog or file chooser and the tool that can answer it.
    pub(crate) fn modal(&self) -> Option<String> {
        if let Some(dialog) = lock(&self.dialog).as_ref() {
            let held = dialog.borrow();
            return Some(format!(
                "- {}: {} (browser_handle_dialog)",
                held.params["type"], held.params["message"]
            ));
        }
        lock(&self.chooser)
            .is_some()
            .then(|| "- File chooser (browser_file_upload)".to_owned())
    }

    pub(super) fn messages(&self, level: &str) -> String {
        let severity = |level: &str| match level {
            "error" => 3,
            "warn" | "warning" => 2,
            "debug" => 0,
            _ => 1,
        };
        lock(&self.console)
            .iter()
            .filter(|(kind, _)| severity(kind) >= severity(level))
            .map(|(kind, text)| format!("[{}] {text}", kind.to_uppercase()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(super) fn requests(&self, args: &Value) -> Result<String> {
        let filter = args["filter"].as_str().map(regex::Regex::new).transpose()?;
        Ok(lock(&self.requests)
            .iter()
            .enumerate()
            .filter(|(_, request)| {
                (args["static"] == true
                    || !matches!(
                        request.kind.as_str(),
                        "Image" | "Font" | "Script" | "Stylesheet"
                    ))
                    && filter
                        .as_ref()
                        .is_none_or(|pattern| pattern.is_match(&request.url))
            })
            .map(|(index, request)| {
                format!(
                    "{index}: [{}] {} => {}",
                    request.method, request.url, request.status
                )
            })
            .collect::<Vec<_>>()
            .join("\n"))
    }

    pub(super) async fn request(
        &self,
        page: &Page,
        args: &Value,
        admission: &super::Admission<'_>,
    ) -> Result<String> {
        let index = usize::try_from(
            args["index"]
                .as_u64()
                .ok_or("Invalid network request index.")?,
        )?;
        let (id, summary) = {
            let requests = lock(&self.requests);
            let request = requests
                .get(index)
                .ok_or("No network request at that index.")?;
            if args["part"] == "response-headers" {
                return Ok(request.response_headers.clone());
            }
            (
                request.id.clone(),
                format!(
                    "{} {}\n{}\n{}",
                    request.method, request.url, request.headers, request.status
                ),
            )
        };
        let (method, key) = match args["part"].as_str() {
            Some("request-body") => ("Network.getRequestPostData", "postData"),
            Some("response-body") => ("Network.getResponseBody", "body"),
            _ => return Ok(summary),
        };
        let reply = page
            .commands(Some(admission))
            .send(method, json!({"requestId":id}))
            .await?;
        Ok(field(&reply, key)?.to_owned())
    }
}
