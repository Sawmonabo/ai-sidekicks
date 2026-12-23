//! Flat `DevTools` sessions over either wire. The reader only routes frames, so decoding one
//! command's result or dropping a caller cannot stop any other page.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use sidekicks_platforms::{PipeChildReader, PipeChildWriter};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

/// A browser operation can fail at either host, in transit or in the page itself.
pub type Result<T> = std::result::Result<T, sidekicks_workflow::engine::ports::PortError>;
const PIPE_MESSAGE_LIMIT: usize = 100 * 1024 * 1024;
/// Upper bound for a debugger operation and its completion event.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(30);
type Reply = std::result::Result<Box<RawValue>, String>;
/// Sends one complete debugger message, without its transport framing.
pub(crate) type SendFrame = dyn Fn(String) -> BoxFuture<'static, Result<()>> + Send + Sync;

#[derive(Default)]
struct Routing {
    downloads: OnceLock<(Weak<Connection>, Arc<crate::saves::Downloads>)>,
    replies: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    loads: Mutex<HashMap<String, Weak<Signals>>>,
    closed: CancellationToken,
}

/// A connection to a Chromium pipe or to one native view's debugger.
pub(crate) struct Connection {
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
    snapshots: crate::snapshot::Snapshots,
    events: crate::tools::events::Events,
    loads: watch::Sender<VecDeque<Load>>,
    changed: watch::Sender<()>,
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
            return downloads.observe(connection, method, &serde_json::from_str(params.get())?);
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
            && let Some(load) = {
                let loads = lock(&self.loads);
                loads.get(session).and_then(Weak::upgrade)
            }
        {
            if matches!(
                method,
                "Page.frameNavigated"
                    | "Page.navigatedWithinDocument"
                    | "Page.loadEventFired"
                    | "Page.frameStoppedLoading"
            ) {
                load.changed.send_replace(());
            }
            let params: Value = serde_json::from_str(params.get())?;
            if method == "Target.attachedToTarget" && params["targetInfo"]["type"] == "iframe" {
                let child = field(&params, "sessionId")?;
                lock(&self.loads).insert(child.to_owned(), Arc::downgrade(&load));
            } else if method == "Target.detachedFromTarget"
                && let Some(child) = params["sessionId"].as_str()
            {
                lock(&self.loads).remove(child);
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
            if method != "Page.lifecycleEvent" {
                load.events.observe(method, params)?;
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
    pub(crate) fn new(write: Box<SendFrame>, closed: CancellationToken) -> Arc<Self> {
        Arc::new(Self {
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
    pub(crate) fn pipe(reader: PipeChildReader, mut writer: PipeChildWriter) -> Arc<Self> {
        let (outbound, mut messages) = mpsc::channel::<String>(8);
        let connection = Self::new(
            Box::new(move |message| {
                let outbound = outbound.clone();
                Box::pin(async move {
                    outbound
                        .send(message)
                        .await
                        .map_err(|_closed| "The browser closed.".into())
                })
            }),
            CancellationToken::new(),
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
                ()=routing.closed.cancelled()=>{},
                result=write=>if let Err(error)=result{tracing::warn!(error=&error as &dyn std::error::Error,"Browser pipe write failed");},
                result=read_pipe(reader,&routing)=>if let Err(error)=result{tracing::warn!(error=error.as_ref(),"Browser pipe read failed");}
            }
            routing.closed.cancel();
            lock(&routing.replies).clear();
        });
        connection
    }

    /// Associates pipe-only download events with this browser's session table.
    pub(crate) fn downloads(self: &Arc<Self>, data: std::path::PathBuf) {
        self.routing.downloads.get_or_init(|| {
            (
                Arc::downgrade(self),
                Arc::new(crate::saves::Downloads::new(data)),
            )
        });
    }

    /// Wake pending calls and history reads as soon as their debugger disappears.
    pub(crate) fn close(&self) {
        self.routing.closed.cancel();
    }

    /// Receives the native debugger's unmodified JSON.
    pub(crate) fn receive(&self, message: &str) -> Result<()> {
        self.routing.receive(message.as_bytes())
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
            (self.write)(message).await?;
            let raw = receiver.await.map_err(|_closed| "The browser closed.")??;
            Ok::<_, sidekicks_workflow::engine::ports::PortError>(serde_json::from_str(raw.get())?)
        };
        tokio::time::timeout(CALL_TIMEOUT, self.routing.closed.run_until_cancelled(call))
            .await
            .map_err(|_elapsed| "The browser didn't answer in time.")?
            .ok_or("The browser closed.")?
    }

    /// Attaches only to the target the host created for this page.
    pub(crate) async fn attach(self: &Arc<Self>, target: String) -> Result<Page> {
        let answer = self
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId":target,"flatten":true}),
            )
            .await?;
        let session = field(&answer, "sessionId")?.to_owned();
        let load = Arc::new(Signals {
            snapshots: crate::snapshot::Snapshots::default(),
            events: crate::tools::events::Events::new(Arc::downgrade(self), session.clone()),
            loads: watch::channel(VecDeque::new()).0,
            changed: watch::channel(()).0,
        });
        lock(&self.routing.loads).insert(session.clone(), Arc::downgrade(&load));
        let page = Page {
            server_ports: Mutex::default(),
            connection: Arc::clone(self),
            session,
            target,
            load,
        };
        page.send("Page.enable", json!({})).await?;
        page.send("Page.setLifecycleEventsEnabled", json!({"enabled":true}))
            .await?;
        page.prepare_snapshots().await?;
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
        if let Some((_, downloads)) = self.connection.routing.downloads.get() {
            downloads.remove(&self.target);
        }
        let owner = Arc::downgrade(&self.load);
        lock(&self.connection.routing.loads).retain(|_, entry| !entry.ptr_eq(&owner));
    }
}

impl Page {
    /// Associates the top-level download frame with the session that owns the tab.
    pub(crate) fn own_downloads(&self, session: &crate::pages::Session) {
        if let Some((_, downloads)) = self.connection.routing.downloads.get() {
            downloads.register(&self.target, session.id, &session.saved);
        }
    }

    /// The current frame and element reference readings.
    pub(crate) fn snapshots(&self) -> &crate::snapshot::Snapshots {
        &self.load.snapshots
    }

    /// A bounded history of agent-visible events for this page.
    pub(crate) fn events(&self) -> &crate::tools::events::Events {
        &self.load.events
    }

    /// Coalesced top-level and subframe changes requiring a fresh history reading.
    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.load.changed.subscribe()
    }

    /// Sends a command to the current top-level page session.
    pub(crate) async fn send(&self, method: &str, params: Value) -> Result<Value> {
        self.connection
            .call(Some(&self.session), method, params)
            .await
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
