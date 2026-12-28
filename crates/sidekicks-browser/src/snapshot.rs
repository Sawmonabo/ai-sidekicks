//! The browser tools and a frozen picture share one isolated world per frame.

mod origins;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures::{StreamExt, future::BoxFuture, stream};
use regex::Regex;
use serde_json::{Value, json};
use sidekicks_contracts::preview::marks::{
    PreviewMarkSnapshotRequest, PreviewMarkSource, PreviewRect,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::cdp::{Commands, Result, field};
use crate::marks::FrozenPage;
use crate::site_data::Visit;

const INJECTED: &str = include_str!("../../sidekicks-daemon/js/dist/playwright/injectedScript.js");
const WORLD: &str = "sidekicks-utility";
const SNAPSHOT: &str = r"function({selector, options}) {
    const root = this.querySelector(this.parseSelector(selector), this.document, false);
    return root ? this.ariaSnapshotJSON(root, options) : {json:[],iframeRefs:[]};
}";
const RENDER: &str = r"function(json) {
    return this.ariaSnapshot.call({ariaSnapshotJSON:()=>({json})}, null, {mode:'ai'});
}";
const SELECT: &str = r"function(selector) {
    return this.querySelector(this.parseSelector(selector), this.document, true);
}";
const WAIT_FOR_TEXT: &str = r"function({text, gone}) {
    const visible = value => {
        const selector = this.parseSelector('internal:text=' + JSON.stringify(value) + 'i');
        const first = this.querySelector(selector, this.document, false);
        return first && this.utils.isElementVisible(first);
    };
    if (text && visible(text)) return true;
    if (gone && !visible(gone)) return false;
    return null;
}";
const LOCATOR: &str = r"function(selector) {
    const element = this.querySelector(this.parseSelector(selector), this.document, true);
    return element && this.utils.asLocator('javascript', this.generateSelectorSimple(element));
}";

/// Playwright references can name an element in a subframe or in the main frame.
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:f([0-9]+))?e[0-9]+$").expect("a snapshot reference"));

/// State lives exactly as long as the debug session, including a picture held over navigation.
#[derive(Default)]
pub(crate) struct Snapshots {
    frames: Mutex<FrameTree>,
    changed: Notify,
    /// The most recent sheet of marks in this page.
    pub(crate) frozen: Arc<Mutex<Option<FrozenPage>>>,
}

#[derive(Default)]
struct FrameTree {
    root: Option<String>,
    owner: Option<CancellationToken>,
    top_site: Option<String>,
    committed: HashSet<Visit>,
    frames: HashMap<String, Frame>,
    next: u64,
    main_loaded: bool,
    view_generation: Option<SafeInt<0>>,
}

#[derive(Default)]
struct Frame {
    storage_pending: bool,
    storage_retry: bool,
    storage: Option<Visit>,
    parent: Option<String>,
    seq: u64,
    session: String,
    context: Option<i64>,
    script: Option<Script>,
}

#[derive(Clone)]
struct Script {
    frame: String,
    context: i64,
    session: String,
    object_id: String,
}

/// An object handle in the target where the referenced element lives.
pub(crate) struct ResolvedRef {
    /// Frame and utility script that resolved this element.
    pub(crate) frame: String,
    /// Object id of the Playwright utility in that same context.
    pub(crate) utility: String,
    /// `DevTools` id of the element.
    pub(crate) object_id: String,
    /// The session in which to use the handle.
    pub(crate) session: String,
}

impl Script {
    fn reference(&self, object_id: &str) -> ResolvedRef {
        ResolvedRef {
            object_id: object_id.to_owned(),
            frame: self.frame.clone(),
            utility: self.object_id.clone(),
            session: self.session.clone(),
        }
    }
}

impl Frame {
    fn reset(&mut self, session: &str, context: Option<i64>) {
        self.script = None;
        self.context = context;
        session.clone_into(&mut self.session);
    }
}

impl FrameTree {
    fn frame(&mut self, id: &str, session: &str, main: bool) -> &mut Frame {
        self.frames.entry(id.to_owned()).or_insert_with(|| {
            let seq = if main && !self.main_loaded {
                0
            } else {
                self.next += 1;
                self.next
            };
            Frame {
                seq,
                session: session.to_owned(),
                ..Frame::default()
            }
        })
    }

    fn navigation(&mut self, session: &str, page: &Value) {
        let Some(id) = page["id"].as_str() else {
            return;
        };
        let main = page["parentId"].is_null();
        if main && self.main_loaded {
            self.frames.remove(id);
        }
        // Capture the committed security principal synchronously. A subsequent redirect
        // or detach can remove this document before a debugger command returns.
        let principal = self.principal(page, session);
        let frame = self.frame(id, session, main);
        frame.reset(session, None);
        frame.storage_pending = page.get("unreachableUrl").is_none();
        frame.storage_retry = false;
        frame.storage = principal;
        if let Some(parent) = page["parentId"].as_str() {
            frame.parent = Some(parent.to_owned());
        }
        if main {
            self.main_loaded = page["url"]
                .as_str()
                .is_some_and(|url| !matches!(url, "" | "about:blank"));
        }
    }

    fn existing(&mut self, node: &Value, session: &str) {
        let page = &node["frame"];
        let Some(id) = page["id"].as_str() else {
            return;
        };
        if let Some(frame) = self.frames.get(id) {
            // An out-of-process page can attach before its initial frame tree arrives.
            if frame.storage.is_none()
                && let Some(principal) = self.principal(page, session)
            {
                let frame = self.frames.get_mut(id).expect("existing frame");
                frame.storage = Some(principal);
                frame.storage_pending = true;
            }
        } else {
            self.navigation(session, page);
        }
        if let Some(children) = node["childFrames"].as_array() {
            for child in children {
                self.existing(child, session);
            }
        }
    }
}

impl Snapshots {
    /// The main debugger distinguishes a page from a child on a separate target.
    pub(crate) fn new(root: &str, owner: Option<&CancellationToken>) -> Self {
        Self {
            frames: Mutex::new(FrameTree {
                root: owner.map(|_| root.to_owned()),
                owner: owner.cloned(),
                ..FrameTree::default()
            }),
            ..Self::default()
        }
    }

    /// Sign-in frames need clearing, but only the dedicated redirect observer can export.
    pub(crate) fn track_sign_in(&self, session: &str) {
        lock(&self.frames).root = Some(session.to_owned());
    }

    /// Browser-wide download events carry a frame id, including for cross-site frames.
    pub(crate) fn contains(&self, frame: &str) -> bool {
        lock(&self.frames).frames.contains_key(frame)
    }

    /// A viewer can still be showing a frame received before a same-address reload.
    pub(crate) fn view_generation(&self) -> SafeInt<0> {
        *lock(&self.frames)
            .view_generation
            .get_or_insert_with(crate::marks::new_generation)
    }

    /// Only a successful opening replaces the frozen sheet. Later page events affect
    /// the next opening, never the sheet being edited.
    pub(crate) fn hold_marks(&self, view: SafeInt<0>, sheet: FrozenPage) -> bool {
        let tree = lock(&self.frames);
        if tree.view_generation != Some(view) {
            return false;
        }
        *lock(&self.frozen) = Some(sheet);
        true
    }

    /// Frame numbers survive same-document navigation and are never reused after a detach.
    pub(crate) fn observe(&self, session: &str, method: &str, params: &Value) {
        let mut tree = lock(&self.frames);
        if matches!(
            method,
            "Page.frameAttached"
                | "Page.frameDetached"
                | "Page.frameNavigated"
                | "Page.frameResized"
                | "Page.navigatedWithinDocument"
        ) {
            tree.view_generation = None;
        }
        match method {
            "Page.frameAttached" => {
                if let Some(id) = params["frameId"].as_str() {
                    tree.frame(id, session, false).parent =
                        params["parentFrameId"].as_str().map(str::to_owned);
                }
            }
            "Page.frameNavigated" => tree.navigation(session, &params["frame"]),
            "Page.frameDetached" if params["reason"] != "swap" => {
                if let Some(id) = params["frameId"].as_str() {
                    tree.frames.remove(id);
                }
            }
            "Target.attachedToTarget" if params["targetInfo"]["type"] == "iframe" => {
                if let (Some(id), Some(child)) = (
                    params["targetInfo"]["targetId"].as_str(),
                    params["sessionId"].as_str(),
                ) {
                    let frame = tree.frame(id, session, false);
                    frame.reset(child, None);
                    frame.storage_pending = true;
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(child) = params["sessionId"].as_str() {
                    for frame in tree
                        .frames
                        .values_mut()
                        .filter(|frame| frame.session == child)
                    {
                        frame.reset(session, None);
                    }
                }
            }
            "Runtime.executionContextCreated" => {
                let context = &params["context"];
                if context["name"] == WORLD
                    && let Some(id) = context["auxData"]["frameId"].as_str()
                    && let Some(frame) = tree.frames.get_mut(id)
                {
                    frame.reset(session, context["id"].as_i64());
                }
            }
            "Runtime.executionContextDestroyed" | "Runtime.executionContextsCleared" => {
                let destroyed = params["executionContextId"].as_i64();
                for frame in tree
                    .frames
                    .values_mut()
                    .filter(|frame| frame.session == session)
                {
                    if destroyed.is_none() || frame.context == destroyed {
                        frame.reset(session, None);
                    }
                }
            }
            _ => return,
        }
        self.changed.notify_waiters();
    }

    async fn context(&self, id: &str, session: &str) -> Result<i64> {
        loop {
            let change = self.changed.notified();
            let context = lock(&self.frames)
                .frames
                .get(id)
                .filter(|frame| frame.session == session)
                .ok_or("The frame detached before its snapshot.")?
                .context;
            if let Some(value) = context {
                return Ok(value);
            }
            change.await;
        }
    }
}

impl Snapshots {
    /// Install before releasing an out-of-process child. Existing frames need the same
    /// world on reattachment, even when they had already loaded before we arrived.
    pub(crate) async fn prepare_session(
        &self,
        connection: &crate::cdp::Connection,
        session: &str,
        root: Option<&crate::tools::events::Events>,
        owner: &Arc<crate::input_owner::Owner>,
    ) -> Result<()> {
        if root.is_none() {
            connection
                .call(Some(session), "Page.enable", json!({}))
                .await?;
        }
        let result = connection
            .call(Some(session), "Page.getFrameTree", json!({}))
            .await?;
        if let Some(events) = root {
            events.initial_frame(&result["frameTree"]["frame"])?;
        }
        lock(&self.frames).existing(&result["frameTree"], session);
        connection
            .call(Some(session), "Runtime.enable", json!({}))
            .await?;
        connection
            .call(
                Some(session),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({
                    "source": crate::screencast::menu::LISTENER,
                    "worldName":WORLD, "runImmediately":true
                }),
            )
            .await?;
        crate::choosers::picker::install(connection, session, false, connection.headless(), owner)
            .await?;
        connection
            .call(
                Some(session),
                "Target.setAutoAttach",
                json!({
                    "autoAttach":true, "waitForDebuggerOnStart":true, "flatten":true,
                    "filter":[{"type":"iframe"},{"type":"worker"}]
                }),
            )
            .await?;
        Ok(())
    }

    /// Each context belongs to its frame and its own flattened session.
    pub(crate) fn worlds(&self) -> Vec<crate::screencast::menu::World> {
        lock(&self.frames)
            .frames
            .iter()
            .filter_map(|(id, frame)| {
                Some(crate::screencast::menu::World {
                    id: id.clone(),
                    session: frame.session.clone(),
                    context: frame.context?,
                    parent: frame.parent.clone(),
                })
            })
            .collect()
    }
}

impl Commands<'_> {
    /// Snapshot of the full page after a browser action.
    pub(crate) async fn snapshot(&self) -> Result<String> {
        self.snapshot_options(None, None, false).await
    }

    /// Playwright renders the stitched tree with the same formatter it uses for a single frame.
    pub(crate) async fn snapshot_options(
        &self,
        target: Option<&str>,
        depth: Option<u64>,
        boxes: bool,
    ) -> Result<String> {
        let (script, selector) = self.selection(target.unwrap_or("body,frameset")).await?;
        let tree = self
            .frame_snapshot(&script, &selector, depth, boxes)
            .await?;
        let reading = self.function(&script, RENDER, tree, true).await?;
        Ok(field(&reading, "value")?.to_owned())
    }

    /// Check both first matches in one utility-world read. True means the requested
    /// text is visible, false means the disappearing text is hidden or absent.
    pub(crate) async fn wait_for_text(
        &self,
        text: Option<&str>,
        gone: Option<&str>,
    ) -> Result<bool> {
        let script = self.main_script().await?;
        loop {
            let reply = self
                .function(
                    &script,
                    WAIT_FOR_TEXT,
                    json!({ "text": text, "gone": gone }),
                    true,
                )
                .await?;
            match reply.get("value") {
                Some(Value::Bool(visible)) => return Ok(*visible),
                Some(Value::Null) => tokio::time::sleep(Duration::from_millis(100)).await,
                _ => return Err("The page could not check the requested text.".into()),
            }
        }
    }

    /// Match the captured loader before injecting anything. Read the scroll origin and
    /// CSS size around the whole frame walk, including out-of-process children.
    pub(crate) async fn snapshot_boxes(
        &self,
        request: &PreviewMarkSnapshotRequest,
    ) -> Result<Option<Value>> {
        let frames = self.send("Page.getFrameTree", json!({})).await?;
        let frame = &frames["frameTree"]["frame"];
        if let PreviewMarkSource::Desktop { loader_id } = &request.source
            && frame["loaderId"].as_str() != Some(loader_id.as_str())
        {
            return Ok(None);
        }
        let script = self.injected(field(frame, "id")?).await?;
        let before = self.mark_viewport(&script).await?;
        let captured = request.viewport;
        // Native bounds divided by zoom can differ from innerWidth/Height by
        // a fraction of a CSS pixel. The two browser readings must agree exactly.
        if captured.width.get() <= 0.
            || captured.height.get() <= 0.
            || (captured.width.get() - before.width.get()).abs() >= 1.
            || (captured.height.get() - before.height.get()).abs() >= 1.
            || (captured.x.get() - before.x.get()).abs() >= 1.
            || (captured.y.get() - before.y.get()).abs() >= 1.
        {
            return Ok(None);
        }
        let tree = self
            .frame_snapshot(&script, "body,frameset", None, true)
            .await?;
        Ok((self.mark_viewport(&script).await? == before).then_some(tree))
    }

    async fn mark_viewport(&self, script: &Script) -> Result<PreviewRect> {
        let mut result = self
            .function(
                script,
                "function(){return {x:scrollX,y:scrollY,width:innerWidth,height:innerHeight}}",
                Value::Null,
                true,
            )
            .await?;
        Ok(serde_json::from_value(result["value"].take())?)
    }

    /// Read the original, unzoomed page in the service's isolated world.
    pub(crate) async fn viewport_metrics(&self) -> Result<crate::host::viewport::Metrics> {
        let script = self.main_script().await?;
        let mut result = self
            .function(
                &script,
                "function(){return {width:innerWidth,height:innerHeight,scale:devicePixelRatio}}",
                Value::Null,
                true,
            )
            .await?;
        Ok(serde_json::from_value(result["value"].take())?)
    }

    async fn main_script(&self) -> Result<Script> {
        let frames = self.send("Page.getFrameTree", json!({})).await?;
        self.injected(field(&frames["frameTree"]["frame"], "id")?)
            .await
    }

    fn frame_snapshot<'a>(
        &'a self,
        script: &'a Script,
        selector: &'a str,
        depth: Option<u64>,
        boxes: bool,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let mut result = self
                .function(
                    script,
                    SNAPSHOT,
                    json!({
                        "selector":selector,"options":{"mode":"ai","boxes":boxes,"depth":depth}
                    }),
                    true,
                )
                .await?;
            let data = &mut result["value"];
            let mut tree = data["json"].take();
            if let Some(refs) = data["iframeRefs"].as_array() {
                let rendered = refs
                    .iter()
                    .filter_map(|value| {
                        let reference = value.as_str()?;
                        let iframe_depth = data["iframeDepths"][reference].as_u64()?;
                        let depth = depth.map(|limit| limit.saturating_sub(iframe_depth + 1));
                        Some((reference.to_owned(), depth))
                    })
                    .collect::<Vec<_>>();
                let mut children =
                    stream::iter(rendered.into_iter().map(|(reference, depth)| async move {
                        let result = self.child_snapshot(script, &reference, depth, boxes).await;
                        (reference, result)
                    }))
                    .buffer_unordered(8);
                while let Some((reference, result)) = children.next().await {
                    match result {
                        Ok(nodes) => {
                            stitch(&mut tree, &reference, &mut Some(nodes));
                        }
                        Err(error) => {
                            tracing::debug!(%error,"an embedded frame closed before its snapshot");
                        }
                    }
                }
            }
            Ok(tree)
        })
    }

    async fn child_snapshot(
        &self,
        parent: &Script,
        reference: &str,
        depth: Option<u64>,
        boxes: bool,
    ) -> Result<Value> {
        let element = self
            .element(parent, &format!("aria-ref={reference}"))
            .await?;
        let describe = self
            .call(
                Some(&element.session),
                "DOM.describeNode",
                json!({"objectId":element.object_id}),
            )
            .await;
        self.connection
            .call(
                Some(&element.session),
                "Runtime.releaseObject",
                json!({"objectId":element.object_id}),
            )
            .await?;
        let id = field(&describe?["node"], "frameId")?.to_owned();
        let child = self.injected(&id).await?;
        if let Some(frame) = lock(&self.snapshots().frames).frames.get_mut(&id) {
            frame.parent = Some(parent.frame.clone());
        }
        self.frame_snapshot(&child, "body,frameset", depth, boxes)
            .await
    }

    async fn injected(&self, id: &str) -> Result<Script> {
        let (session, seq) = {
            let tree = lock(&self.snapshots().frames);
            let frame = tree
                .frames
                .get(id)
                .ok_or("The frame is no longer on the page.")?;
            if let Some(script) = &frame.script {
                return Ok(script.clone());
            }
            (frame.session.clone(), frame.seq)
        };
        let context = tokio::time::timeout(
            Duration::from_secs(2),
            self.snapshots().context(id, &session),
        )
        .await??;
        let reply = self
            .call(
                Some(&session),
                "Runtime.evaluate",
                json!({
                    "contextId":context,"expression":format!("{INJECTED}({seq})")
                }),
            )
            .await?;
        let script = Script {
            frame: id.to_owned(),
            context,
            session,
            object_id: field(&reply["result"], "objectId")?.to_owned(),
        };
        let mut tree = lock(&self.snapshots().frames);
        let frame = tree
            .frames
            .get_mut(id)
            .filter(|frame| {
                frame.seq == seq
                    && frame.context == Some(context)
                    && frame.session == script.session
            })
            .ok_or("The frame navigated during its snapshot.")?;
        frame.script = Some(script.clone());
        Ok(script)
    }

    async fn selection(&self, target: &str) -> Result<(Script, String)> {
        if let Some(captures) = REFERENCE.captures(target) {
            let seq = captures
                .get(1)
                .map_or(Ok(0), |digits| digits.as_str().parse::<u64>())?;
            let script = lock(&self.snapshots().frames)
                .frames
                .values()
                .find(|frame| frame.seq == seq)
                .and_then(|frame| frame.script.clone())
                .ok_or("This reference is no longer in the page snapshot.")?;
            Ok((script, format!("aria-ref={target}")))
        } else {
            Ok((self.main_script().await?, target.to_owned()))
        }
    }

    /// Resolve an element in the frame that issued a reference or by its Playwright selector.
    pub(crate) async fn resolve_selector(&self, target: &str) -> Result<ResolvedRef> {
        let (script, selector) = self.selection(target).await?;
        self.element(&script, &selector).await
    }

    /// Resolve a child frame's owner inside its own parent utility world.
    pub(crate) async fn frame_owner(&self, child: &str) -> Result<ResolvedRef> {
        let parent = {
            let tree = lock(&self.snapshots().frames);
            tree.frames
                .get(child)
                .and_then(|frame| frame.parent.as_ref())
                .and_then(|id| tree.frames.get(id))
                .and_then(|frame| frame.script.clone())
                .ok_or("The enclosing frame is no longer in the page snapshot.")?
        };
        let owner = self
            .call(
                Some(&parent.session),
                "DOM.getFrameOwner",
                json!({"frameId": child}),
            )
            .await?;
        let node = owner["backendNodeId"]
            .as_u64()
            .ok_or("The frame has no enclosing element.")?;
        let result = self
            .call(
                Some(&parent.session),
                "DOM.resolveNode",
                json!({
                    "backendNodeId":node, "executionContextId":parent.context,
                    "objectGroup":"sidekicks-action"
                }),
            )
            .await?;
        Ok(parent.reference(field(&result["object"], "objectId")?))
    }

    /// The Playwright expression for reproducing an action against this element.
    pub(crate) async fn locator(&self, target: &str) -> Result<String> {
        let (script, selector) = self.selection(target).await?;
        let result = self
            .function(&script, LOCATOR, json!(selector), true)
            .await?;
        Ok(field(&result, "value")?.to_owned())
    }

    async fn element(&self, script: &Script, selector: &str) -> Result<ResolvedRef> {
        let result = self
            .function(script, SELECT, json!(selector), false)
            .await?;
        let id = result["objectId"]
            .as_str()
            .ok_or("The referenced element is no longer on the page.")?;
        Ok(script.reference(id))
    }

    async fn function(
        &self,
        script: &Script,
        function: &str,
        argument: Value,
        by_value: bool,
    ) -> Result<Value> {
        let mut result = self
            .call(
                Some(&script.session),
                "Runtime.callFunctionOn",
                json!({
                    "objectId":script.object_id, "objectGroup":"sidekicks-action",
                    "functionDeclaration":function,
                    "arguments":[{"value":argument}],"returnByValue":by_value
                }),
            )
            .await?;
        if let Some(exception) = result.get("exceptionDetails") {
            return Err(exception["exception"]["description"]
                .as_str()
                .or_else(|| exception["text"].as_str())
                .unwrap_or("The page could not provide its snapshot.")
                .to_owned()
                .into());
        }
        Ok(result["result"].take())
    }
}

fn stitch(tree: &mut Value, reference: &str, children: &mut Option<Value>) {
    let Some(nodes) = tree.as_array_mut() else {
        return;
    };
    for node in nodes.iter_mut().filter(|node| node.is_object()) {
        if node["role"] == "iframe" && node["ref"] == reference {
            if let Some(value) = children.take()
                && value.as_array().is_some_and(|nodes| !nodes.is_empty())
            {
                node["children"] = value;
            }
            return;
        }
        if let Some(nested) = node.get_mut("children") {
            stitch(nested, reference, children);
        }
        if children.is_none() {
            return;
        }
    }
}
