//! Hit checks run in the isolated utility world of each frame, but Chromium takes
//! pointer input on the top-level page. A child target has its own viewport.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::wire::id::mint_uuid_v7;

use super::{ACTION_TIMEOUT, Admission, Cleanup, Element, value};
use crate::cdp::{Page, Result, field};

const READY: &str = r"async function(element, {alignment, enabled}){
    const states = enabled ? ['visible', 'enabled', 'stable'] : ['visible', 'stable'];
    if (await this.checkElementStates(element, states, true)) return false;
    if (alignment)
        element.scrollIntoView({block:alignment, inline:alignment, behavior:'instant'});
    return true;
}";

const VIEWPORT: &str = r"function(){
    return {width:innerWidth, height:innerHeight, left:scrollX, top:scrollY};
}";

const HIT: &str = r"function(element, point){
    return this.expectHitTarget(point, element) === 'done';
}";

const INTERCEPT: &str = r"function(element, {id, kind, point}){
    const handler = this.setupHitTargetInterceptor(element, kind, point, false);
    if (typeof handler === 'string') return false;
    this.sidekicksHit = { id, handler };
    return true;
}";

const STOP: &str = r"function(id){
    if (this.sidekicksHit?.id !== id) return 'done';
    const {handler} = this.sidekicksHit;
    delete this.sidekicksHit;
    return handler.stop();
}";

/// What the page needs to accept at this point.
#[derive(Clone, Copy)]
pub(super) enum Action {
    Click,
    Hover,
    Drag,
    Edit,
    Inspect,
}

/// A checked point or capture rectangle in page coordinates.
pub(super) struct Hit {
    /// The input parameters for this action.
    pub(super) data: Value,
    intercept: Option<Cleanup>,
}

impl Hit {
    /// Stop the interceptor after input, including when a click opens a modal or navigates.
    pub(super) async fn finish(self, page: &Page, admission: &Admission<'_>) -> Result<()> {
        if let Some(guard) = self.intercept {
            // A JavaScript dialog stalls script execution until answered. Drop
            // submits the same cleanup without blocking the answer on the tab lock.
            if page.events().modal().is_some() || admission.check().is_err() {
                return Ok(());
            }
            let reply = guard.finish().await;
            if admission.check().is_ok() && value(reply?)? != "done" {
                return Err("Another element intercepted the pointer.".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Deserialize)]
struct Viewport {
    width: f64,
    height: f64,
    left: f64,
    top: f64,
}

#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

impl Point {
    fn json(self) -> Value {
        json!({"x":self.x, "y":self.y})
    }

    fn clip(self, viewport: Viewport) -> Self {
        Self {
            x: self.x.clamp(0.0, viewport.width),
            y: self.y.clamp(0.0, viewport.height),
        }
    }
}

// Map a child viewport to its content quad. Keep the mapping for each ancestor
// so a covering element outside the target frame cannot receive its click.
#[derive(Clone, Copy)]
struct Transform {
    origin: Point,
    across: Point,
    down: Point,
}

impl Transform {
    const ROOT: Self = Self {
        origin: Point { x: 0.0, y: 0.0 },
        across: Point { x: 1.0, y: 0.0 },
        down: Point { x: 0.0, y: 1.0 },
    };

    fn child(quad: [Point; 4], size: Viewport) -> Option<Self> {
        let [origin, right, _, bottom] = quad;
        if size.width <= 0.0 || size.height <= 0.0 {
            return None;
        }
        let frame = Self {
            origin,
            across: Point {
                x: (right.x - origin.x) / size.width,
                y: (right.y - origin.y) / size.width,
            },
            down: Point {
                x: (bottom.x - origin.x) / size.height,
                y: (bottom.y - origin.y) / size.height,
            },
        };
        (frame.determinant().abs() > f64::EPSILON).then_some(frame)
    }

    fn determinant(self) -> f64 {
        self.across.x * self.down.y - self.across.y * self.down.x
    }

    fn local(self, point: Point) -> Point {
        let x = point.x - self.origin.x;
        let y = point.y - self.origin.y;
        let det = self.determinant();
        Point {
            x: (x * self.down.y - y * self.down.x) / det,
            y: (y * self.across.x - x * self.across.y) / det,
        }
    }

    fn project(self, quad: [f64; 8]) -> [Point; 4] {
        std::array::from_fn(|index| {
            let x = quad[2 * index];
            let y = quad[2 * index + 1];
            self.map(x, y)
        })
    }

    fn map(self, x: f64, y: f64) -> Point {
        Point {
            x: self.origin.x + x * self.across.x + y * self.down.x,
            y: self.origin.y + x * self.across.y + y * self.down.y,
        }
    }
}

/// Use the same iframe-content projection when a keyboard menu was positioned by
/// the child document. A quad is relative to the enclosing debugger session.
pub(crate) fn frame_point(
    quad: [f64; 8],
    width: f64,
    height: f64,
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    let frame = Transform::child(
        Transform::ROOT.project(quad),
        Viewport {
            width,
            height,
            left: 0.0,
            top: 0.0,
        },
    )?;
    let point = frame.map(x, y);
    Some((point.x, point.y))
}

fn center(quad: [Point; 4], viewport: Viewport) -> Option<Point> {
    let clipped = quad.map(|point| point.clip(viewport));
    let mut twice_area = 0.0;
    let mut center = Point { x: 0.0, y: 0.0 };
    for (index, point) in clipped.iter().enumerate() {
        let next = clipped[(index + 1) % 4];
        twice_area += point.x * next.y - point.y * next.x;
        center.x += point.x;
        center.y += point.y;
    }
    // Playwright accepts one visible CSS pixel, allowing for subpixel rounding.
    let middle = |sum: f64| (sum / 4.0 * 100.0).trunc() / 100.0;
    (twice_area.abs() / 2.0 > 0.99).then_some(Point {
        x: middle(center.x),
        y: middle(center.y),
    })
}

impl Element<'_> {
    fn utility_call(&self, function: &str, args: &Value) -> Value {
        json!({
            "objectId":self.reference.utility,
            "functionDeclaration":function,
            "arguments":[{"objectId": self.reference.object_id},{"value":args}],
            "returnByValue":true, "awaitPromise":true
        })
    }

    async fn utility(&self, page: &Page, function: &str, args: &Value) -> Result<Value> {
        let reply = page
            .commands(Some(self.admission))
            .call(
                Some(&self.reference.session),
                "Runtime.callFunctionOn",
                self.utility_call(function, args),
            )
            .await?;
        value(reply)
    }

    async fn quads(&self, page: &Page) -> Result<Vec<[f64; 8]>> {
        let mut reply = page
            .commands(Some(self.admission))
            .call(
                Some(&self.reference.session),
                "DOM.getContentQuads",
                json!({"objectId":self.reference.object_id}),
            )
            .await?;
        Ok(serde_json::from_value(reply["quads"].take())?)
    }

    // An iframe's border and padding aren't part of its child's coordinate space.
    async fn content_box(&self, page: &Page) -> Result<[f64; 8]> {
        let mut reply = page
            .commands(Some(self.admission))
            .call(
                Some(&self.reference.session),
                "DOM.getBoxModel",
                json!({"objectId":self.reference.object_id}),
            )
            .await?;
        Ok(serde_json::from_value(reply["model"]["content"].take())?)
    }

    async fn viewport(&self, page: &Page) -> Result<Viewport> {
        Ok(serde_json::from_value(
            self.utility(page, VIEWPORT, &Value::Null).await?,
        )?)
    }

    async fn ancestors(&self, page: &Page) -> Result<Vec<Self>> {
        let commands = page.commands(Some(self.admission));
        let tree = commands.send("Page.getFrameTree", json!({})).await?;
        let main = field(&tree["frameTree"]["frame"], "id")?;
        let mut owners = Vec::new();
        let mut seen = HashSet::new();
        let mut child = self.reference.frame.clone();
        while child != main {
            if !seen.insert(child.clone()) {
                return Err("The frame tree changed during the action.".into());
            }
            let reference = commands.frame_owner(&child).await?;
            child.clone_from(&reference.frame);
            owners.push(Self {
                admission: self.admission,
                connection: Arc::clone(&self.connection),
                reference,
            });
        }
        owners.reverse();
        Ok(owners)
    }

    async fn intercept(&self, page: &Page, point: Point, kind: &str) -> Result<Option<Cleanup>> {
        let id = mint_uuid_v7().to_string();
        let setup = self.utility_call(
            INTERCEPT,
            &json!({"id":id, "kind":kind, "point":point.json()}),
        );
        let stop = json!({
            "objectId":self.reference.utility, "functionDeclaration":STOP,
            "arguments":[{"value":id}], "returnByValue":true
        });
        let (guard, reply) = Cleanup::with_release(
            page,
            &self.reference.session,
            "Runtime.callFunctionOn",
            setup,
            stop,
            self.admission,
        )
        .await?;
        if value(reply)? == true {
            Ok(Some(guard))
        } else {
            guard.complete();
            Ok(None)
        }
    }

    async fn hit(&self, page: &Page, action: Action, owners: &[Self]) -> Result<Option<Hit>> {
        let root = owners.first().unwrap_or(self).viewport(page).await?;
        let mut frame = Transform::ROOT;
        let mut session = Transform::ROOT;
        let mut parents = Vec::with_capacity(owners.len());
        for (index, owner) in owners.iter().enumerate() {
            parents.push(frame);
            let child = owners.get(index + 1).unwrap_or(self);
            let quad = owner.content_box(page).await?;
            let Some(next) = Transform::child(session.project(quad), child.viewport(page).await?)
            else {
                return Ok(None);
            };
            frame = next;
            if child.reference.session != owner.reference.session {
                session = frame;
            }
        }
        let Some((quad, point)) = self
            .quads(page)
            .await?
            .into_iter()
            .map(|quad| session.project(quad))
            .find_map(|quad| center(quad, root).map(|point| (quad, point)))
        else {
            return Ok(None);
        };
        for (owner, transform) in owners.iter().zip(parents) {
            if owner
                .utility(page, HIT, &transform.local(point).json())
                .await?
                != true
            {
                return Ok(None);
            }
        }
        let local = frame.local(point);
        let intercept = match action {
            Action::Click | Action::Hover => {
                let kind = if matches!(action, Action::Click) {
                    "mouse"
                } else {
                    "hover"
                };
                let Some(guard) = self.intercept(page, local, kind).await? else {
                    return Ok(None);
                };
                Some(guard)
            }
            Action::Drag | Action::Edit | Action::Inspect => {
                if self.utility(page, HIT, &local.json()).await? != true {
                    return Ok(None);
                }
                None
            }
        };
        let mut data = point.json();
        if matches!(action, Action::Inspect) {
            let left = quad.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
            let top = quad.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
            let right = quad.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
            let bottom = quad.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
            data = json!({"x":left+root.left, "y":top+root.top, "width":right-left,"height":bottom-top});
        }
        Ok(Some(Hit { data, intercept }))
    }

    async fn scroll(&self, page: &Page) -> Result<()> {
        page.commands(Some(self.admission))
            .call(
                Some(&self.reference.session),
                "DOM.scrollIntoViewIfNeeded",
                json!({"objectId":self.reference.object_id}),
            )
            .await?;
        Ok(())
    }

    /// Retry only the checks before input, never a dispatched click.
    pub(super) async fn point(&self, page: &Page, action: Action) -> Result<Hit> {
        let wait = async {
            let owners = self.ancestors(page).await?;
            let enabled = matches!(action, Action::Click | Action::Edit);
            if !owners.is_empty() {
                self.scroll(page).await?;
            }
            let pauses = [0, 20, 100, 100].into_iter().chain(std::iter::repeat(500));
            let alignments = [None, Some("end"), Some("center"), Some("start")]
                .into_iter()
                .cycle();
            for (pause, alignment) in pauses.zip(alignments) {
                self.admission
                    .wait(tokio::time::sleep(Duration::from_millis(pause)))
                    .await?;
                if self
                    .utility(
                        page,
                        READY,
                        &json!({"enabled":enabled,"alignment":alignment}),
                    )
                    .await?
                    != true
                {
                    continue;
                }
                if alignment.is_none() {
                    self.scroll(page).await?;
                }
                if let Some(hit) = self.hit(page, action, &owners).await? {
                    return Ok(hit);
                }
            }
            Err("The selected element is not actionable.".into())
        };
        tokio::time::timeout(ACTION_TIMEOUT, wait)
            .await
            .map_err(|_elapsed| "The element did not become actionable in time.")?
    }
}
