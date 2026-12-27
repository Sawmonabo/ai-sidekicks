//! Flat `DevTools` sessions over either wire. The reader only routes frames, so decoding one
//! command's result or dropping a caller cannot stop any other page.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sidekicks_contracts::preview::screencast::PreviewInputMessageId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{PipeChildReader, PipeChildWriter};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::screencast::DeviceInput;
use crate::site_data::Profile;
use crate::tools::{Admission, Expired};

mod children;
pub(crate) use children::SignInTarget;

/// A browser operation can fail at either host, in transit or in the page itself.
pub type Result<T> = std::result::Result<T, sidekicks_workflow::engine::ports::PortError>;
/// Chromium bounds a single DevTools message to this many bytes.
pub(crate) const PIPE_MESSAGE_LIMIT: usize = 100 * 1024 * 1024;
/// Upper bound for a debugger operation and its completion event.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(30);
type Reply = std::result::Result<Box<RawValue>, String>;
type BeforeSend<'a> = Box<dyn FnOnce() -> Result<()> + Send + 'a>;
/// Sends one complete debugger message, without its transport framing.
pub(crate) type SendFrame = dyn for<'a> Fn(
        String,
        Option<PreviewInputMessageId>,
        bool,
        BeforeSend<'a>,
    ) -> BoxFuture<'a, Result<()>>
    + Send
    + Sync;

/// Only waits for capacity are cancelable. An accepted command still owns its reply.
pub(crate) struct Dispatch<'a> {
    admission: Option<&'a Admission<'a>>,
    accepted: AtomicBool,
}

impl<'a> Dispatch<'a> {
    /// The local handoff of one command on either browser transport.
    pub(crate) fn new(admission: Option<&'a Admission<'a>>) -> Self {
        Self {
            admission,
            accepted: AtomicBool::new(false),
        }
    }

    /// Called once at the writer, after every capacity wait.
    pub(crate) fn accept(&self) -> Result<()> {
        if let Some(admission) = self.admission {
            admission.check()?;
            self.accepted.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Wake a blocked sender on revocation, retaining a request already queued.
    pub(crate) async fn submit<T, E>(
        &self,
        request: impl Future<Output = std::result::Result<T, E>>,
    ) -> Result<T>
    where
        E: Into<sidekicks_workflow::engine::ports::PortError>,
    {
        tokio::pin!(request);
        if let Some(admission) = self.admission {
            match admission.wait(&mut request).await {
                Ok(result) => return result.map_err(Into::into),
                Err(_) if !self.accepted.load(Ordering::Acquire) => return Err(Expired.into()),
                Err(_) => {}
            }
        }
        request.await.map_err(Into::into)
    }
}

#[derive(Default)]
struct Routing {
    downloads: OnceLock<(Weak<Connection>, Arc<crate::saves::Downloads>)>,
    replies: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    loads: Mutex<HashMap<String, Attachment>>,
    closed: CancellationToken,
}

/// A connection to a Chromium pipe or to one native view's debugger.
pub(crate) struct Connection {
    /// Identifies the storage partition shared by pages on this debugger.
    pub(crate) profile: Profile,
    write: Box<SendFrame>,
    routing: Arc<Routing>,
    next: AtomicU64,
    available: Semaphore,
}

struct Pending<'a> {
    id: u64,
    routing: &'a Routing,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        lock(&self.routing.replies).remove(&self.id);
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.close();
    }
}

struct Signals {
    connection: Weak<Connection>,
    input: Arc<crate::input_owner::Owner>,
    snapshots: crate::snapshot::Snapshots,
    events: Arc<crate::tools::events::Events>,
    loads: watch::Sender<VecDeque<Load>>,
    changed: watch::Sender<u64>,
}

struct Attachment {
    load: Weak<Signals>,
    sign_in: Option<Weak<crate::site_data::SignInOrigins>>,
    awaiting_policy: bool,
}

#[derive(Default)]
struct Load {
    loader: String,
    dom: bool,
    loaded: bool,
    idle: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame<'a> {
    id: Option<u64>,
    session_id: Option<&'a str>,
    method: Option<&'a str>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    error: Option<ProtocolError>,
}

#[derive(Deserialize)]
struct ProtocolError {
    message: String,
}

impl Routing {
    fn receive(&self, bytes: &[u8]) -> Result<()> {
        let frame: Frame<'_> = serde_json::from_slice(bytes)?;
        if let (
            Some(method @ ("Browser.downloadWillBegin" | "Browser.downloadProgress")),
            Some(params),
            Some((connection, downloads)),
        ) = (frame.method, frame.params, self.downloads.get())
        {
            let event: Value = serde_json::from_str(params.get())?;
            let owner = if method == "Browser.downloadWillBegin" {
                let frame = field(&event, "frameId")?;
                lock(&self.loads)
                    .values()
                    .filter_map(|entry| entry.load.upgrade())
                    .find(|load| load.snapshots.contains(frame))
                    .map(|load| Arc::clone(&load.input))
            } else {
                None
            };
            return downloads.observe(connection, method, &event, owner.as_deref());
        }
        if frame.method == Some("Target.detachedFromTarget")
            && frame.session_id.is_none()
            && let Some(params) = frame.params
        {
            let params: Value = serde_json::from_str(params.get())?;
            if let Some(load) = lock(&self.loads)
                .remove(field(&params, "sessionId")?)
                .and_then(|entry| entry.load.upgrade())
            {
                load.events.cast.end();
                if self.downloads.get().is_none() {
                    self.closed.cancel();
                }
            }
            return Ok(());
        }
        if let Some(id) = frame.id {
            if let Some(reply) = lock(&self.replies).remove(&id) {
                let answer = frame.result.map(ToOwned::to_owned).ok_or_else(|| {
                    frame.error.map_or_else(
                        || "Chromium returned an empty reply.".to_owned(),
                        |error| error.message,
                    )
                });
                drop(reply.send(answer));
            }
        } else if let Some(method) = frame.method
            && let (Some(session), Some(params)) = (frame.session_id, frame.params)
            && let Some((load, params)) = self.page_event(session, method, params)?
        {
            if method == "Page.frameNavigated" {
                load.input.dismiss();
            }
            let child_attached = method == "Target.attachedToTarget"
                && matches!(
                    params["targetInfo"]["type"].as_str(),
                    Some("iframe" | "worker")
                );
            if child_attached {
                let child = field(&params, "sessionId")?;
                self.attach(child, &load);
            } else if method == "Target.detachedFromTarget"
                && let Some(child) = params["sessionId"].as_str()
            {
                lock(&self.loads).remove(child);
                load.changed
                    .send_modify(|detached| *detached = detached.wrapping_add(1));
            }
            if matches!(
                method,
                "Page.frameAttached"
                    | "Page.frameNavigated"
                    | "Page.frameDetached"
                    | "Target.attachedToTarget"
                    | "Target.detachedFromTarget"
                    | "Runtime.executionContextCreated"
                    | "Runtime.executionContextDestroyed"
                    | "Runtime.executionContextsCleared"
            ) {
                load.snapshots.observe(session, method, &params);
            }
            if let Some(connection) = load.connection.upgrade()
                && crate::choosers::observe(&connection, session, method, &params, &load.input)?
            {
                return Ok(());
            }
            if child_attached && let Some(connection) = load.connection.upgrade() {
                let worker = params["targetInfo"]["type"] == "worker";
                let child = field(&params, "sessionId")?.to_owned();
                let signals = Arc::clone(&load);
                tokio::spawn(async move {
                    let prepared = if worker {
                        crate::choosers::picker::install(
                            &connection,
                            &child,
                            true,
                            connection.headless(),
                            &signals.input,
                        )
                        .await
                    } else {
                        signals
                            .snapshots
                            .prepare_session(&connection, &child, None, &signals.input)
                            .await
                    };
                    // A failed utility script cannot skip the network gate.
                    if let Err(error) = prepared {
                        tracing::debug!(
                            error = error.as_ref(),
                            "Could not prepare the child debugger"
                        );
                    }
                    if !worker {
                        signals.changed.send_modify(|_| {});
                    }
                    let initialized = if worker {
                        signals.events.install_network(&connection, &child).await
                    } else {
                        signals.events.initialize(&connection, &child).await
                    };
                    if let Err(error) = initialized {
                        tracing::debug!(error = error.as_ref(), "Child setup did not complete");
                    }
                });
            }
            if method != "Page.lifecycleEvent" {
                if load.events.observe(session, method, params)?
                    || matches!(
                        method,
                        "Page.frameNavigated" | "Page.navigatedWithinDocument"
                    )
                {
                    load.changed.send_modify(|_| {});
                }
                return Ok(());
            }
            if let (Some(loader), Some(name)) =
                (params["loaderId"].as_str(), params["name"].as_str())
            {
                load.loads.send_if_modified(|recent| {
                    if !matches!(name, "DOMContentLoaded" | "load" | "networkIdle") {
                        return false;
                    }
                    if !recent.iter().any(|state| state.loader == loader) {
                        if recent.len() >= 128 {
                            recent.pop_front();
                        }
                        recent.push_back(Load {
                            loader: loader.to_owned(),
                            ..Load::default()
                        });
                    }
                    let Some(state) = recent.iter_mut().find(|state| state.loader == loader) else {
                        return false;
                    };
                    match name {
                        "DOMContentLoaded" => state.dom = true,
                        "load" => state.loaded = true,
                        "networkIdle" => state.idle = true,
                        _ => return false,
                    }
                    true
                });
            }
        }
        Ok(())
    }

    fn oversized(&self, prefix: &[u8]) {
        // Read the id before the incomplete result. The parser will reject the missing tail.
        struct Capture<'a>(&'a mut Option<u64>);
        impl<'de> serde::de::Visitor<'de> for Capture<'_> {
            type Value = ();
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a DevTools reply")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<(), A::Error> {
                while let Some(key) = map.next_key::<&str>()? {
                    if key == "id" {
                        *self.0 = Some(map.next_value()?);
                        break;
                    }
                    map.next_value::<serde::de::IgnoredAny>()?;
                }
                Ok(())
            }
        }
        let mut id = None;
        drop(serde::Deserializer::deserialize_map(
            &mut serde_json::Deserializer::from_slice(prefix),
            Capture(&mut id),
        ));
        if let Some(id) = id
            && let Some(reply) = lock(&self.replies).remove(&id)
        {
            drop(reply.send(Err("The browser reply was too large.".to_owned())));
        } else {
            tracing::warn!("Chromium sent a message larger than the pipe limit");
        }
    }
}

impl Connection {
    /// Routes writes through a native debugger. Reports come back through receive.
    pub(crate) fn new(
        write: Box<SendFrame>,
        closed: CancellationToken,
        profile: Profile,
    ) -> Arc<Self> {
        Arc::new(Self {
            profile,
            write,
            routing: Arc::new(Routing {
                closed,
                ..Routing::default()
            }),
            next: AtomicU64::new(1),
            available: Semaphore::new(32),
        })
    }

    /// A single writer completes each NUL frame even when its caller is canceled.
    pub(crate) fn pipe(
        reader: PipeChildReader,
        mut writer: PipeChildWriter,
        profile: Profile,
    ) -> Arc<Self> {
        let (outbound, mut messages) = mpsc::channel::<String>(8);
        let connection = Self::new(
            Box::new(move |message, _input, _viewport, check| {
                let outbound = outbound.clone();
                Box::pin(async move {
                    let slot = outbound
                        .reserve()
                        .await
                        .map_err(|_closed| "The browser closed.")?;
                    check()?;
                    slot.send(message);
                    Ok(())
                })
            }),
            CancellationToken::new(),
            profile,
        );
        let routing = Arc::clone(&connection.routing);
        tokio::spawn(async move {
            let write = async move {
                while let Some(message) = messages.recv().await {
                    writer.write_all(message.as_bytes()).await?;
                    writer.write_all(&[0]).await?;
                    writer.flush().await?;
                }
                Ok::<_, std::io::Error>(())
            };
            tokio::select! {
                () = routing.closed.cancelled() => {},
                result = write => if let Err(error) = result {
                    tracing::warn!(error = &error as &dyn std::error::Error,
                        "Browser pipe write failed");
                },
                result = read_pipe(reader, &routing) => if let Err(error) = result {
                    tracing::warn!(error = error.as_ref(), "Browser pipe read failed");
                }
            }
            routing.closed.cancel();
            if let Some((_, downloads)) = routing.downloads.get() {
                downloads.disconnect();
            }
            lock(&routing.replies).clear();
        });
        connection
    }

    /// Associates pipe-only download events with this browser's session table.
    pub(crate) fn downloads(self: &Arc<Self>, staging: crate::saves::Staging) {
        self.routing.downloads.get_or_init(|| {
            (
                Arc::downgrade(self),
                Arc::new(crate::saves::Downloads::new(staging)),
            )
        });
    }

    /// A visible pane or download keeps the shared pipe alive even without tool commands.
    pub(crate) fn streaming(&self) -> bool {
        lock(&self.routing.loads)
            .values()
            .filter_map(|entry| entry.load.upgrade())
            .any(|signals| signals.events.cast.active())
            || self
                .routing
                .downloads
                .get()
                .is_some_and(|(_, downloads)| downloads.busy())
    }

    /// Wake pending calls and history reads as soon as their debugger disappears.
    pub(crate) fn close(&self) {
        self.routing.closed.cancel();
    }

    /// Receives the native debugger's unmodified JSON.
    pub(crate) fn receive(&self, message: &str) -> Result<()> {
        self.routing.receive(message.as_bytes())
    }

    /// Wake pending approvals and waits when this debugger leaves.
    pub(crate) fn lifetime(&self) -> CancellationToken {
        self.routing.closed.child_token()
    }

    /// Whether the underlying process or debugger has disconnected.
    pub(crate) fn closed(&self) -> bool {
        self.routing.closed.is_cancelled()
    }

    /// Sends one request and decodes its response only after routing.
    pub(crate) async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        self.call_checked(session, method, params, None, || Ok(()))
            .await
    }

    /// Check a delayed tool immediately before submitting its command to the debugger.
    /// Propagate refusal without enqueueing anything.
    pub(crate) async fn call_checked(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        admission: Option<&Admission<'_>>,
        accepted: impl FnOnce() -> Result<()> + Send,
    ) -> Result<Value> {
        self.dispatch(session, method, params, admission, None, accepted)
            .await
    }

    /// Send device input through the usual single writer and authorize its exact viewer
    /// only after waiting for capacity.
    pub(crate) async fn device(
        &self,
        session: &str,
        method: &str,
        params: Value,
        device: &DeviceInput,
    ) -> Result<Value> {
        self.device_checked(session, method, params, device, || Ok(()))
            .await
    }

    /// A chooser reply additionally checks the originating execution context at dispatch.
    pub(crate) async fn device_checked(
        &self,
        session: &str,
        method: &str,
        params: Value,
        device: &DeviceInput,
        accepted: impl FnOnce() -> Result<()> + Send,
    ) -> Result<Value> {
        self.dispatch(Some(session), method, params, None, Some(device), || {
            device.check()?;
            accepted()
        })
        .await
    }

    /// Only the pipe owns the browser-wide download stream.
    pub(crate) fn headless(&self) -> bool {
        self.routing.downloads.get().is_some()
    }

    async fn dispatch(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        admission: Option<&Admission<'_>>,
        device: Option<&DeviceInput>,
        accepted: impl FnOnce() -> Result<()> + Send,
    ) -> Result<Value> {
        let dispatch = Dispatch::new(admission);
        let call = async {
            let _permit = self.available.acquire().await?;
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            let mut message = json!({"id":id,"method":method,"params":params});
            if let Some(session) = session {
                message["sessionId"] = session.into();
            }
            let message = message.to_string();
            if message.len() > PIPE_MESSAGE_LIMIT {
                return Err("The browser command was too large.".into());
            }
            let (sender, receiver) = oneshot::channel();
            lock(&self.routing.replies).insert(id, sender);
            let _pending = Pending {
                id,
                routing: &self.routing,
            };
            let input = device.map(|device| device.message_id.clone()).or_else(|| {
                (method.starts_with("Input.") && method != "Input.setInterceptDrags"
                    || method == "DOM.setFileInputFiles"
                    || (method == "Page.setInterceptFileChooserDialog"
                        && params["enabled"] == true
                        && session.is_some_and(|id| {
                            lock(&self.routing.loads)
                                .get(id)
                                .and_then(|entry| entry.load.upgrade())
                                .is_some_and(|load| load.input.acting())
                        }))
                    || params["userGesture"] == true)
                    .then(|| {
                        PreviewInputMessageId::new(mint_uuid_v7().to_string()).expect("input UUID")
                    })
            });
            (self.write)(
                message,
                input.clone(),
                device.is_some(),
                Box::new(|| {
                    if self.closed() {
                        return Err("The browser closed.".into());
                    }
                    dispatch.accept()?;
                    accepted()?;
                    if let Some(input) = input
                        && let Some(session) = session
                        && let Some(load) = lock(&self.routing.loads)
                            .get(session)
                            .and_then(|entry| entry.load.upgrade())
                    {
                        load.input.sent(input, device);
                    }
                    Ok(())
                }),
            )
            .await?;
            let raw = receiver.await.map_err(|_closed| "The browser closed.")??;
            Ok::<_, sidekicks_workflow::engine::ports::PortError>(serde_json::from_str(raw.get())?)
        };
        tokio::time::timeout(
            CALL_TIMEOUT,
            self.routing
                .closed
                .run_until_cancelled(dispatch.submit(call)),
        )
        .await
        .map_err(|_elapsed| "The browser didn't answer in time.")?
        .ok_or("The browser closed.")?
    }

    /// Attaches only to the target the host created for this page.
    pub(crate) async fn attach(
        self: &Arc<Self>,
        target: String,
        observers: Option<crate::tools::events::Observers>,
    ) -> Result<Page> {
        let answer = self
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
            )
            .await?;
        let session = field(&answer, "sessionId")?.to_owned();
        let load = Arc::new(Signals {
            connection: Arc::downgrade(self),
            input: Arc::default(),
            snapshots: crate::snapshot::Snapshots::default(),
            events: Arc::new(crate::tools::events::Events::new(
                self,
                session.clone(),
                observers,
            )),
            loads: watch::channel(VecDeque::new()).0,
            changed: watch::channel(0).0,
        });
        self.routing.attach(&session, &load);
        let page = Page {
            headless: None,
            server_ports: Mutex::default(),
            connection: Arc::clone(self),
            session,
            target,
            load,
        };
        page.send("Page.enable", json!({})).await?;
        page.send("Page.setLifecycleEventsEnabled", json!({"enabled":true}))
            .await?;
        page.snapshots()
            .prepare_session(self, &page.session, Some(page.events()), page.input_owner())
            .await?;
        Ok(page)
    }
}

async fn read_pipe(reader: PipeChildReader, routing: &Routing) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut message = Vec::new();
    let mut oversized = false;
    loop {
        let input = reader.fill_buf().await?;
        if input.is_empty() {
            return Ok(());
        }
        let end = input.iter().position(|byte| *byte == 0);
        let length = end.unwrap_or(input.len());
        if message.len() + length > PIPE_MESSAGE_LIMIT {
            oversized = true;
        }
        if !oversized {
            message.extend_from_slice(&input[..length]);
        }
        reader.consume(length + usize::from(end.is_some()));
        if end.is_some() {
            if oversized {
                routing.oversized(&message);
            } else if !message.is_empty()
                && let Err(error) = routing.receive(&message)
            {
                tracing::warn!(
                    error = error.as_ref(),
                    "Chromium sent an unreadable message"
                );
            }
            message.clear();
            if message.capacity() > 1024 * 1024 {
                message.shrink_to(8192);
            }
            oversized = false;
        }
    }
}

/// A single attached target. Only typed page operations get access to the command channel.
pub(crate) struct Page {
    /// Only session pages served by the background browser emulate their own zoom.
    pub(crate) headless: Option<crate::host::viewport::Headless>,
    /// Guest ports keyed only by entries still present in Chromium's history.
    pub(crate) server_ports: Mutex<HashMap<i64, sidekicks_contracts::wire::integer::Port>>,
    /// Underlying debugger used for commands targeting a child frame.
    pub(crate) connection: Arc<Connection>,
    /// Target id associated with this page on its host.
    pub(crate) target: String,
    /// The flattened session id on this connection.
    pub(crate) session: String,
    load: Arc<Signals>,
}

impl Drop for Page {
    fn drop(&mut self) {
        self.end_access();
    }
}

impl Page {
    /// Claim the next picker or delayed download for the complete admitted call.
    pub(crate) async fn begin_action(
        &self,
        admission: Option<&Admission<'_>>,
    ) -> Result<crate::input_owner::Action<'_>> {
        let guard = self.input_owner().begin();
        if self.headless.is_some() || self.events().modal().is_some() {
            self.input_owner().sent(
                PreviewInputMessageId::new(mint_uuid_v7().to_string()).expect("input UUID"),
                None,
            );
        } else {
            self.commands(admission)
                .send(
                    "Page.setInterceptFileChooserDialog",
                    json!({"enabled":true}),
                )
                .await?;
        }
        Ok(guard)
    }

    /// One action at a time owns the inputs across this page's frames.
    pub(crate) fn input_owner(&self) -> &Arc<crate::input_owner::Owner> {
        &self.load.input
    }

    /// The current frame and element reference readings.
    pub(crate) fn snapshots(&self) -> &crate::snapshot::Snapshots {
        &self.load.snapshots
    }

    /// A bounded history of agent-visible events for this page.
    pub(crate) fn events(&self) -> &Arc<crate::tools::events::Events> {
        &self.load.events
    }

    /// Page changes, with a generation for detachments that invalidate emulation.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.load.changed.subscribe()
    }

    /// Sends a command to the current top-level page session.
    pub(crate) async fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.connection
            .call(Some(&self.session), method, params)
            .await
    }

    /// Borrow this target for a checked series of nested reads or commands.
    pub(crate) fn commands<'a>(&'a self, admission: Option<&'a Admission<'a>>) -> Commands<'a> {
        Commands {
            page: self,
            admission,
        }
    }
}

/// The original page's command channel with the caller's dispatch check.
pub(crate) struct Commands<'a> {
    page: &'a Page,
    admission: Option<&'a Admission<'a>>,
}

impl std::ops::Deref for Commands<'_> {
    type Target = Page;

    fn deref(&self) -> &Page {
        self.page
    }
}

impl Commands<'_> {
    /// Send to a top-level or child-frame debugger after checking the original page.
    pub(crate) async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        self.connection
            .call_checked(session, method, params, self.admission, || Ok(()))
            .await
    }

    /// Send to the top-level session on the selected page.
    pub(crate) async fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.call(Some(&self.session), method, params).await
    }

    /// Chromium can acknowledge a navigation while its old document is already inactive.
    /// Wait for the next page event and repeat only the read, never the navigation itself.
    pub(crate) async fn navigation_history(&self, expected: Option<i64>) -> Result<(Value, usize)> {
        let mut changes = self.changes();
        let read = async {
            loop {
                match self.send("Page.getNavigationHistory", json!({})).await {
                    Ok(history) => {
                        let current = history["currentIndex"]
                            .as_u64()
                            .and_then(|at| usize::try_from(at).ok())
                            .ok_or("The page has no current entry.")?;
                        let id = history["entries"][current]["id"]
                            .as_i64()
                            .ok_or("The page has no current entry.")?;
                        if expected.is_none_or(|wanted| wanted == id) {
                            return Ok((history, current));
                        }
                    }
                    Err(error) => {
                        if error.to_string() != "Not attached to an active page" {
                            return Err(error);
                        }
                    }
                }
                changes.changed().await?;
            }
        };
        self.wait_for_page(read).await?
    }

    async fn wait_for_page<T>(&self, event: impl Future<Output = T>) -> Result<T> {
        tokio::time::timeout(
            CALL_TIMEOUT,
            self.connection.routing.closed.run_until_cancelled(event),
        )
        .await
        .map_err(|_elapsed| "The page took too long to load.")?
        .ok_or_else(|| "The browser closed.".into())
    }

    /// Waits for the requested milestone on the loader that accepted navigation.
    pub(crate) async fn navigate(&self, address: &str, wait: &str) -> Result<()> {
        let reply = self.send("Page.navigate", json!({"url":address})).await?;
        if let Some(error) = reply["errorText"].as_str() {
            return Err(error.to_owned().into());
        }
        if let Some(loader) = reply["loaderId"].as_str() {
            let mut loads = self.load.loads.subscribe();
            let waiting = loads.wait_for(|recent| {
                recent.iter().any(|load| {
                    load.loader == loader
                        && match wait {
                            "networkidle" => load.idle,
                            "load" => load.loaded,
                            _ => load.dom || load.loaded,
                        }
                })
            });
            let _loaded = self.wait_for_page(waiting).await??;
        }
        if !matches!(wait, "" | "load" | "domcontentloaded" | "networkidle") {
            self.wait_for_selector(wait).await?;
        }
        Ok(())
    }
}

/// A mandatory string in a `DevTools` response.
pub(crate) fn field<'a>(object: &'a Value, name: &str) -> Result<&'a str> {
    object[name]
        .as_str()
        .ok_or_else(|| "Chromium returned an incomplete response.".into())
}
