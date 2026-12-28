//! One Chromium stream per page. Browser credit belongs to the newest picture. The first
//! acknowledgment of it, or its replacement, returns that credit exactly once. Each viewer
//! independently has at most one picture in flight, and never retains its bytes while waiting.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::{Arc, Mutex, Weak};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_artifact::picture_size::inspect_picture;
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::jsonrpc::framing::MAX_ONE_ATTACHMENT_BYTES;
use sidekicks_contracts::preview::marks::PreviewPoint;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::screencast::{
    PreviewInputMessageId, PreviewScreencastAcknowledgmentToken as Token,
    PreviewScreencastElement as Element, PreviewScreencastFrameMetadata as Metadata,
    PreviewScreencastSubscribeRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::number::Number;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio_util::sync::CancellationToken;

use super::Viewer;
use crate::cdp::{Connection, Result};
use crate::pages::Refusal;
use crate::saves::Staging;

/// The view points per frame pixel and where the page begins inside the host's view.
#[derive(Clone, Copy)]
pub(super) struct Geometry {
    x: f64,
    y: f64,
    top: f64,
    pub(super) scale: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FrameData {
    device_width: f64,
    device_height: f64,
    offset_top: f64,
    page_scale_factor: f64,
    scroll_offset_x: f64,
    scroll_offset_y: f64,
}

/// A single browser stream, owned by the attached service session.
pub(crate) struct Cast {
    connection: Weak<Connection>,
    session: String,
    running: AsyncMutex<Option<(i64, i64)>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    watchers: HashMap<PeerId, Arc<Watching>>,
    latest: Option<Frame>,
    sequence: u64,
}

struct Frame {
    metadata: Metadata,
    image: Bytes<1, MAX_ONE_ATTACHMENT_BYTES>,
    geometry: Geometry,
    credit: Option<i64>,
}

#[derive(Default)]
struct Delivery {
    sequence: u64,
    pending: Option<(Token, Geometry)>,
    shown: Option<Geometry>,
    menu: Option<Element>,
    files: VecDeque<Element>,
}

/// A single subscription. Replacing even the same viewer retires its old delivery and menu.
pub(crate) struct Watching {
    /// Authority proven on the channel.
    pub(crate) viewer: Viewer,
    size: (i64, i64),
    delivery: Mutex<Delivery>,
    ready: Notify,
    /// Canceled on close, replacement and disconnect.
    pub(crate) ended: CancellationToken,
}

/// Holds this page open until the subscription is dropped or its host disappears.
pub struct Subscription {
    page: PreviewPageId,
    cast: Arc<Cast>,
    watching: Arc<Watching>,
    debugger: CancellationToken,
    staging: Staging,
    session: Option<SessionId>,
    files: watch::Receiver<()>,
    prefer_file: bool,
}

impl Cast {
    /// Construct with the original target's own debugger, before navigation starts.
    pub(crate) fn new(connection: &Arc<Connection>, session: String) -> Self {
        Self {
            connection: Arc::downgrade(connection),
            session,
            running: AsyncMutex::default(),
            state: Mutex::default(),
        }
    }

    /// A live stream keeps its page and the background process in use.
    pub(crate) fn active(&self) -> bool {
        !lock(&self.state).watchers.is_empty()
    }

    /// Cancel every subscriber when a page closes, even if the shared pipe stays open.
    pub(crate) fn end(&self) {
        let mut state = lock(&self.state);
        for (_, watching) in state.watchers.drain() {
            watching.ended.cancel();
        }
        state.latest = None;
    }

    pub(super) async fn subscribe(
        self: &Arc<Self>,
        viewer: Viewer,
        request: PreviewScreencastSubscribeRequest,
        lifetime: CancellationToken,
        staging: &Staging,
    ) -> Result<Subscription> {
        let debugger = self.connection.upgrade().ok_or(Refusal::NoPage)?.lifetime();
        let watching = Arc::new(Watching {
            viewer,
            size: (request.max_width.get(), request.max_height.get()),
            delivery: Mutex::default(),
            ready: Notify::new(),
            ended: lifetime.child_token(),
        });
        {
            let mut state = lock(&self.state);
            let key = &watching.viewer.peer;
            if state
                .watchers
                .get(key)
                .is_some_and(|prior| prior.viewer.transport > watching.viewer.transport)
            {
                return Err(Refusal::NoPage.into());
            }
            if let Some(prior) = state.watchers.insert(key.clone(), Arc::clone(&watching)) {
                prior.ended.cancel();
            }
        }
        let subscription = Subscription {
            debugger,
            files: staging.queue().changes(),
            staging: staging.clone(),
            session: request.session_id,
            prefer_file: false,
            page: request.page_id,
            watching,
            cast: Arc::clone(self),
        };
        self.configure(false).await?;
        subscription.watching.check()?;
        Ok(subscription)
    }

    /// The live watcher that owns input and captured frames for this transport.
    pub(crate) fn viewer(&self, viewer: &Viewer) -> Result<Arc<Watching>> {
        let watching = lock(&self.state)
            .watchers
            .get(&viewer.peer)
            .filter(|slot| slot.viewer == *viewer)
            .cloned()
            .ok_or(Refusal::NoPage)?;
        watching.check()?;
        Ok(watching)
    }

    /// Serialize start, stop and reassertion without holding a registry lock over a reply.
    pub(crate) async fn configure(&self, detached: bool) -> Result<()> {
        let mut running = self.running.lock().await;
        let next = lock(&self.state)
            .watchers
            .values()
            .map(|w| w.size)
            .reduce(|(w, h), (x, y)| (w.max(x), h.max(y)));
        if *running == next && !detached {
            return Ok(());
        }
        let connection = self.connection.upgrade().ok_or(Refusal::NoPage)?;
        if running.is_some() {
            connection
                .call(Some(&self.session), "Page.stopScreencast", json!({}))
                .await?;
            *running = None;
            lock(&self.state).latest = None;
        }
        if let Some((width, height)) = next {
            // Record the owed stop even if the subscribe call goes away while awaiting the reply.
            *running = next;
            connection
                .call(
                    Some(&self.session),
                    "Page.startScreencast",
                    json!({
                        "format":"jpeg", "quality":75, "maxWidth":width, "maxHeight":height
                    }),
                )
                .await?;
        }
        Ok(())
    }

    /// Called by the flat-session reader. Never wait for a device or another debugger message.
    pub(crate) fn frame(&self, data: &Value, view_generation: SafeInt<0>) -> Result<()> {
        let credit = data["sessionId"].as_i64().ok_or("Missing frame credit.")?;
        let frame = match Frame::read(data, credit, view_generation) {
            Ok(frame) => frame,
            Err(error) => {
                self.release(credit);
                return Err(error);
            }
        };
        let mut state = lock(&self.state);
        if state.watchers.is_empty() {
            self.release(credit);
            return Ok(());
        }
        state.sequence = state.sequence.wrapping_add(1);
        if let Some(old) = state.latest.replace(frame)
            && let Some(credit) = old.credit
        {
            self.release(credit);
        }
        for viewer in state.watchers.values() {
            if lock(&viewer.delivery).pending.is_none() {
                viewer.ready.notify_one();
            }
        }
        Ok(())
    }

    pub(super) fn acknowledge(&self, viewer: &Viewer, token: &Token) -> Result<()> {
        let watcher = self.viewer(viewer)?;
        let mut state = lock(&self.state);
        let mut delivery = lock(&watcher.delivery);
        if let Some((_, geometry)) = delivery.pending.take_if(|(id, _)| id == token) {
            delivery.shown = Some(geometry);
            if state.sequence == delivery.sequence {
                if let Some(credit) = state.latest.as_mut().and_then(|frame| frame.credit.take()) {
                    self.release(credit);
                }
            } else {
                watcher.ready.notify_one();
            }
        }
        Ok(())
    }

    fn release(&self, credit: i64) {
        let Some(connection) = self.connection.upgrade() else {
            return;
        };
        let session = self.session.clone();
        tokio::spawn(async move {
            if let Err(error) = connection
                .call(
                    Some(&session),
                    "Page.screencastFrameAck",
                    json!({"sessionId":credit}),
                )
                .await
            {
                tracing::debug!(
                    error = error.as_ref(),
                    "Couldn't acknowledge a Preview frame"
                );
            }
        });
    }
}

impl Watching {
    /// Release an outstanding read after new device credit arrives.
    pub(crate) fn wake(&self) {
        self.ready.notify_one();
    }

    /// File prompts and disk refusals do not need frame credit.
    pub(crate) fn file_event(&self, event: Element) -> Result<()> {
        self.check()?;
        let mut delivery = lock(&self.delivery);
        if delivery.files.len() >= 64 {
            self.ended.cancel();
            return Err(Refusal::NoPage.into());
        }
        delivery.files.push_back(event);
        self.wake();
        Ok(())
    }

    /// Navigation can retire an input before the feed has credit for its question.
    pub(crate) fn withdraw_chooser(&self, id: &PreviewInputMessageId) {
        lock(&self.delivery).files.retain(
            |event| !matches!(event, Element::FileChooser {message_id,..} if message_id == id),
        );
    }

    /// Reject a disconnected or superseded viewer.
    pub(crate) fn check(&self) -> Result<()> {
        if self.ended.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        Ok(())
    }

    pub(super) fn geometry(&self) -> Result<Geometry> {
        let delivery = lock(&self.delivery);
        delivery
            .shown
            .or_else(|| delivery.pending.as_ref().map(|(_, geometry)| *geometry))
            .ok_or_else(|| Refusal::NoPage.into())
    }

    pub(super) fn menu(&self, menu: Element) {
        lock(&self.delivery).menu = Some(menu);
        self.ready.notify_one();
    }
}

impl Subscription {
    /// Pull only with channel credit. The feed skips superseded frames while awaiting an ack.
    pub async fn next(&mut self) -> Result<Option<Element>> {
        loop {
            if self.debugger.is_cancelled() || self.watching.ended.is_cancelled() {
                return Ok(None);
            }
            if !self.prefer_file
                && let Some(element) = self.take()
            {
                self.prefer_file = true;
                return Ok(Some(element));
            }
            self.prefer_file = false;
            self.files.borrow_and_update();
            if let Some(file) = self
                .staging
                .queue()
                .next(
                    self.staging.root(),
                    &self.watching,
                    self.session,
                    &self.page,
                )
                .await?
            {
                return Ok(Some(file));
            }
            if let Some(element) = self.take() {
                self.prefer_file = true;
                return Ok(Some(element));
            }
            tokio::select! {
                () = self.watching.ready.notified() => {},
                _ = self.files.changed() => {},
                () = self.watching.ended.cancelled() => return Ok(None),
                () = self.debugger.cancelled() => return Ok(None),
            }
        }
    }

    fn take(&self) -> Option<Element> {
        let state = lock(&self.cast.state);
        let mut delivery = lock(&self.watching.delivery);
        if let Some(event) = delivery.files.pop_front() {
            return Some(event);
        }
        if let Some(menu) = delivery.menu.take() {
            return Some(menu);
        }
        if delivery.pending.is_some() || state.sequence == delivery.sequence {
            return None;
        }
        let frame = state.latest.as_ref()?;
        let token = Token::new(mint_uuid_v7().to_string()).expect("a frame token");
        delivery.pending = Some((token.clone(), frame.geometry));
        delivery.sequence = state.sequence;
        Some(Element::Frame {
            page_id: self.page.clone(),
            metadata: frame.metadata,
            image_data: frame.image.clone(),
            ack_token: token,
        })
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.watching.ended.cancel();
        self.staging.queue().detached(&self.watching);
        let removed = {
            let mut state = lock(&self.cast.state);
            let key = &self.watching.viewer.peer;
            if state
                .watchers
                .get(key)
                .is_some_and(|slot| Arc::ptr_eq(slot, &self.watching))
            {
                state.watchers.remove(key);
                true
            } else {
                false
            }
        };
        if removed {
            let cast = Arc::clone(&self.cast);
            tokio::spawn(async move {
                if let Err(error) = cast.configure(false).await {
                    tracing::debug!(error = error.as_ref(), "Couldn't update the Preview stream");
                }
            });
        }
    }
}

impl Frame {
    fn read(data: &Value, credit: i64, view_generation: SafeInt<0>) -> Result<Self> {
        let jpeg = data["data"].as_str().ok_or("Missing frame.")?;
        if jpeg.len() > MAX_ONE_ATTACHMENT_BYTES.div_ceil(3) * 4 {
            return Err("Preview frame exceeds the attachment limit.".into());
        }
        let image = Bytes::new(STANDARD.decode(jpeg)?.into()).ok_or("Invalid frame size.")?;
        let size = inspect_picture(Cursor::new(image.as_bytes()))?.ok_or("Missing image size.")?;
        // Chromium also sends its own capture timestamps. The public metadata excludes them.
        let data = FrameData::deserialize(&data["metadata"])?;
        let metadata = Metadata {
            view_generation,
            device_width: sidekicks_contracts::wire::number::NonNegativeNumber::new(
                data.device_width,
            )
            .ok_or("Invalid view width.")?,
            device_height: sidekicks_contracts::wire::number::NonNegativeNumber::new(
                data.device_height,
            )
            .ok_or("Invalid view height.")?,
            page_scale_factor: sidekicks_contracts::wire::number::PositiveNumber::new(
                data.page_scale_factor,
            )
            .ok_or("Invalid page scale.")?,
            offset_top: Number::new(data.offset_top).ok_or("Invalid offset.")?,
            scroll_offset_x: Number::new(data.scroll_offset_x).ok_or("Invalid scroll offset.")?,
            scroll_offset_y: Number::new(data.scroll_offset_y).ok_or("Invalid scroll offset.")?,
        };
        let geometry = Geometry {
            x: data.device_width / f64::from(u32::try_from(size.width.get())?),
            y: data.device_height / f64::from(u32::try_from(size.height.get())?),
            top: data.offset_top,
            scale: data.page_scale_factor,
        };
        if geometry.x <= 0.0 || geometry.y <= 0.0 {
            return Err("Empty Preview geometry.".into());
        }
        Ok(Self {
            image,
            geometry,
            metadata,
            credit: Some(credit),
        })
    }
}

impl Geometry {
    pub(super) fn page(self, point: PreviewPoint, zoom: f64) -> (f64, f64) {
        let scale = self.scale * zoom;
        (
            point.x.get() * self.x / scale,
            (point.y.get() * self.y - self.top) / scale,
        )
    }

    pub(super) fn picture(self, x: f64, y: f64) -> Option<PreviewPoint> {
        Some(PreviewPoint {
            x: Number::new(x / self.x)?,
            y: Number::new((y + self.top) / self.y)?,
        })
    }
}
