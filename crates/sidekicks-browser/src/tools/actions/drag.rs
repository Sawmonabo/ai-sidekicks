//! A native HTML drag carries Chromium's data. A mouse-driven control gets its
//! ordinary move and release instead. Only an explicit file drop supplies paths.

use serde_json::{Value, json};
use sidekicks_contracts::wire::id::mint_uuid_v7;

use super::{ACTION_TIMEOUT, Action, Admission, Cleanup, Element, mouse_event, value};
use crate::cdp::{Page, Result};

const LISTEN: &str = r"function(source, id) {
    const controller = new AbortController();
    const capture = {capture:true, signal:controller.signal};
    let drag;
    let contested = false;
    const interrupt = event => { if (event.isTrusted) contested = true; };
    window.addEventListener('mousedown', interrupt, capture);
    window.addEventListener('dragstart', event => {
        if (!event.isTrusted) return;
        if (drag || !event.composedPath().includes(source)) contested = true;
        drag = event;
    }, capture);
    this.sidekicksDrag?.controller.abort();
    this.sidekicksDrag = {id, controller, finish: async () => {
        await new Promise(resolve => setTimeout(resolve, 0));
        controller.abort();
        if (contested) throw Error('The drag source changed.');
        return !!drag && !drag.defaultPrevented;
    }};
}";

const FINISH: &str = r"function(id) {
    const record = this.sidekicksDrag;
    if (record?.id !== id) throw Error('The drag ended.');
    delete this.sidekicksDrag;
    return record.finish();
}";

impl Element<'_> {
    async fn listen(&self, page: &Page) -> Result<Cleanup> {
        let id = mint_uuid_v7().to_string();
        let command = |function: &str, arguments: Value| {
            json!({
                "objectId":self.reference.utility,"functionDeclaration":function,
                "arguments":arguments,"returnByValue":true,"awaitPromise":true
            })
        };
        let (listener, reply) = Cleanup::with_release(
            page,
            &self.reference.session,
            "Runtime.callFunctionOn",
            command(
                LISTEN,
                json!([{"objectId":self.reference.object_id},{"value":id}]),
            ),
            command(FINISH, json!([{"value":id}])),
            self.admission,
        )
        .await?;
        value(reply)?;
        Ok(listener)
    }

    async fn drag_data(&self, page: &Page, to: &Value) -> Result<Option<Value>> {
        let listener = self.listen(page).await?;
        let (interception, _) = Cleanup::with_release(
            page,
            &page.session,
            "Input.setInterceptDrags",
            json!({"enabled":true}),
            json!({"enabled":false}),
            self.admission,
        )
        .await?;
        let mut data = page.events().intercepted_drag();
        let movement = self.move_mouse(page, to, true, 0).await;
        let source = listener.finish().await;
        interception.finish().await?;
        movement?;
        if value(source?)? != true {
            return Ok(None);
        }
        let mut event = self
            .admission
            .wait(tokio::time::timeout(ACTION_TIMEOUT, data.recv()))
            .await?
            .map_err(|_elapsed| "The browser did not return the dragged data.")??;
        let mut payload = event["data"].take();
        if !payload["items"].is_array()
            || !payload["dragOperationsMask"].is_u64()
            || payload
                .get("files")
                .is_some_and(|files| !files.as_array().is_some_and(Vec::is_empty))
        {
            return Err("The page did not provide a valid drag. Use a file drop for files.".into());
        }
        Ok(Some(json!({
            "items":payload["items"].take(),
            "dragOperationsMask":payload["dragOperationsMask"],
        })))
    }

    /// Keep a release owed for ordinary pointer drags. A native drag finishes with
    /// the drop itself, so no extra mouse release can click the destination.
    pub(super) async fn drag_to(&self, page: &Page, destination: &Self) -> Result<()> {
        let hit = self.point(page, Action::Click).await?;
        self.move_mouse(page, &hit.data, false, 0).await?;
        let mut release = self.press(page, &hit.data, "left", 1, 0).await?;
        let movement = async {
            hit.finish(page, self.admission).await?;
            let to = destination.point(page, Action::Drag).await?.data;
            let data = self.drag_data(page, &to).await?;
            Ok((to, data))
        }
        .await;
        let result = match movement {
            Ok((to, Some(data))) => {
                return drop_at(page, self.admission, &to, &data, Some(release), || Ok(())).await;
            }
            Ok((to, None)) => {
                release.parameters = Some(mouse_event(&to, "mouseReleased", "left", 1, 0));
                self.move_mouse(page, &to, true, 0).await
            }
            Err(error) => Err(error),
        };
        release.finish().await?;
        result
    }
}

/// File drops and intercepted drags use the same acceptance and cancellation path.
pub(super) async fn drop_at(
    page: &Page,
    admission: &Admission<'_>,
    point: &Value,
    data: &Value,
    native: Option<Cleanup>,
    accepted: impl FnOnce() -> Result<()> + Send,
) -> Result<()> {
    let event = |phase: &str| json!({"type":phase, "x":point["x"], "y":point["y"],"data":data});
    let method = "Input.dispatchDragEvent";
    let abort = json!({"type":"dragCancel","x":point["x"],"y":point["y"],
        "data":{"items":[],"dragOperationsMask":0}});
    let mut cancel = if let Some(mut press) = native {
        // Chromium already intercepted this gesture. From here its sole release
        // is a drag cancel or the accepted drop, even if the reply gets lost.
        press.method = method;
        press.parameters = Some(abort);
        if let Err(error) = page
            .commands(Some(admission))
            .send(method, event("dragEnter"))
            .await
        {
            press.finish().await?;
            return Err(error);
        }
        press
    } else {
        let (external, _) = Cleanup::with_release(
            page,
            &page.session,
            method,
            event("dragEnter"),
            abort,
            admission,
        )
        .await?;
        external
    };
    let result = async {
        page.commands(Some(admission))
            .send(method, event("dragOver"))
            .await?;
        cancel.end(event("drop"), Some(admission), accepted).await
    }
    .await;
    cancel.finish().await?;
    result?;
    Ok(())
}
