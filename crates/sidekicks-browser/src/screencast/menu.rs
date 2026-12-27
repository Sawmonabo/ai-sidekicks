//! A trusted, uncanceled event is the only source of a device menu. The utility
//! context stays private to its document, including nested cross-process frames.

use std::sync::{Arc, Weak};

use serde_json::{Value, json};
use sidekicks_contracts::preview::marks::PreviewPoint;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::page_host::PreviewPageMenuReportRequest;
use sidekicks_contracts::preview::screencast::{
    PreviewInputMessageId, PreviewMenuEdit, PreviewScreencastElement,
};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::input::Trigger;
use super::{DeviceInput, EditRefused, Watching};
use crate::cdp::{Page, Result};
use crate::input_owner::Owner;
use crate::pages::public_address;
use crate::tools::actions::frame_point;

/// Capture during dispatch but inspect defaultPrevented only after the page's handlers ran.
/// Compare DOM objects and selection positions inside this world, never send password text.
pub(crate) const LISTENER: &str = r"
(() => {
  if (globalThis.previewMenu) return;
  let trigger, event, target, saved, canEdit, canCut;
  function selectionState() {
    const field = document.activeElement;
    const range = getSelection();
    return [field, field?.selectionStart, field?.selectionEnd, range?.anchorNode,
            range?.anchorOffset, range?.focusNode, range?.focusOffset];
  }
  addEventListener('contextmenu', e => {
    if (!trigger || !e.isTrusted) return;
    const path = e.composedPath();
    event = event === undefined ? e : false;
    target = [path[0],path.find(node => node instanceof HTMLAnchorElement)?.href];
  },true);
  globalThis.previewMenu = (op,id,edit) => {
    if (op === 'arm') {
      trigger=id; event=undefined; target=undefined; saved=undefined;
      return true;
    }
    if (trigger !== id) return null;
    if (op === 'read') {
      if (!event || event.defaultPrevented) { trigger=undefined; return event===false ? false : null; }
      const [field,link] = target;
      const text = field instanceof HTMLTextAreaElement ||
          (field instanceof HTMLInputElement && field.selectionStart != null);
      const editable = field?.isContentEditable || (text && !field.disabled && !field.readOnly);
      const selection = field?.type === 'password' ? '' : text ?
          field.value.slice(field.selectionStart, field.selectionEnd) : String(getSelection() ?? '');
      saved=selectionState();
      canEdit=!!editable; canCut=canEdit && selection.length>0;
      return { link, editable:!!editable, selection, x:event.clientX,y:event.clientY };
    }
    trigger=undefined;
    if (!saved || !selectionState().every((v,i)=>v===saved[i])) return false;
    if (edit.kind === 'paste') return canEdit && document.execCommand('insertText',false,edit.text);
    if (edit.kind === 'cut' && !canCut) return false;
    return document.execCommand(edit.kind === 'cut' ? 'delete' : 'selectAll');
  };
})();
";

/// The one menu which may still accept an edit.
pub(crate) struct Menu {
    /// The message which opened the menu.
    pub(crate) message_id: PreviewInputMessageId,
    watching: Weak<Watching>,
    pub(super) world: Option<World>,
}

impl Menu {
    /// A new subscription cannot consume a menu from the same peer's previous stream.
    pub(crate) fn belongs_to(&self, watching: &Arc<Watching>, id: &PreviewInputMessageId) -> bool {
        &self.message_id == id && self.watching.ptr_eq(&Arc::downgrade(watching))
    }
}

pub(super) fn native(owner: &Owner, request: PreviewPageMenuReportRequest) {
    let Some(device) = owner.trigger(&request.message_id) else {
        return;
    };
    let menu = request.menu;
    let Some(point) = device
        .geometry
        .picture(menu.point.x.get(), menu.point.y.get())
    else {
        return;
    };
    offer(
        owner,
        &device,
        None,
        PreviewScreencastElement::Menu {
            page_id: request.page_id,
            message_id: request.message_id,
            point,
            link_url: menu
                .link_url
                .and_then(|link| public_address(Url::parse(link.as_str()).ok()?).ok()),
            is_editable: menu.is_editable,
            can_cut: menu.can_cut,
            can_copy: menu.can_copy,
            selection_text: menu.selection_text.filter(|_| menu.can_copy),
        },
    );
}

fn offer(
    owner: &Owner,
    device: &DeviceInput,
    world: Option<World>,
    element: PreviewScreencastElement,
) {
    if let Some(watching) = device.watching.upgrade()
        && owner.offer_menu(Menu {
            message_id: device.message_id.clone(),
            watching: device.watching.clone(),
            world,
        })
    {
        watching.menu(element);
    }
}

/// Coordinates of a document's isolated world on the existing flat debugger.
#[derive(Clone)]
pub(crate) struct World {
    /// Frame in the observed tree.
    pub(crate) id: String,
    /// The debug session that owns it.
    pub(crate) session: String,
    /// Changes when the document is replaced.
    pub(crate) context: i64,
    /// Used to translate a keyboard menu from frame to target coordinates.
    pub(crate) parent: Option<String>,
}

impl World {
    async fn evaluate(
        &self,
        page: &Page,
        expression: String,
        check: impl FnOnce() -> Result<()> + Send,
    ) -> Result<Value> {
        let mut answer = page
            .connection
            .call_checked(
                Some(&self.session),
                "Runtime.evaluate",
                json!({"contextId":self.context,"expression":expression,"returnByValue":true}),
                None,
                check,
            )
            .await?;
        if !answer["exceptionDetails"].is_null() {
            return Err(EditRefused.into());
        }
        Ok(answer["result"]["value"].take())
    }

    pub(super) async fn edit(
        &self,
        page: &Page,
        id: &PreviewInputMessageId,
        edit: &PreviewMenuEdit,
        watching: &Watching,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let expression = format!("previewMenu('edit',{}, {})", json!(id), json!(edit));
        let applied = self
            .evaluate(page, expression, || {
                if cancel.is_cancelled() {
                    return Err(EditRefused.into());
                }
                watching.check()
            })
            .await;
        if !matches!(applied, Ok(Value::Bool(true))) {
            return Err(EditRefused.into());
        }
        Ok(())
    }

    // DOM.getBoxModel already includes ancestors inside the same debugger session.
    // Project again only where the frame lives in its own target.
    async fn point(
        &self,
        page: &Page,
        worlds: &[Self],
        device: &DeviceInput,
        mut x: f64,
        mut y: f64,
    ) -> Result<PreviewPoint> {
        let mut child = self;
        let mut remaining = worlds.len();
        while let Some(parent) = &child.parent {
            remaining = remaining.checked_sub(1).ok_or(EditRefused)?;
            let parent = worlds.iter().find(|w| w.id == *parent).ok_or(EditRefused)?;
            let size = child
                .evaluate(page, "[innerWidth,innerHeight]".into(), || Ok(()))
                .await?;
            let session = Some(parent.session.as_str());
            let node = page
                .connection
                .call(session, "DOM.getFrameOwner", json!({"frameId":child.id}))
                .await?;
            let mut model = page
                .connection
                .call(
                    session,
                    "DOM.getBoxModel",
                    json!({"backendNodeId":node["backendNodeId"]}),
                )
                .await?;
            let quad = serde_json::from_value(model["model"]["content"].take())?;
            (x, y) = frame_point(
                quad,
                size[0].as_f64().ok_or(EditRefused)?,
                size[1].as_f64().ok_or(EditRefused)?,
                x,
                y,
            )
            .ok_or(EditRefused)?;
            child = parent;
            while let Some(next) = &child.parent {
                let next = worlds.iter().find(|w| w.id == *next).ok_or(EditRefused)?;
                if next.session != child.session {
                    break;
                }
                remaining = remaining.checked_sub(1).ok_or(EditRefused)?;
                child = next;
            }
        }
        device
            .geometry
            .picture(x * device.geometry.scale, y * device.geometry.scale)
            .ok_or_else(|| EditRefused.into())
    }
}

pub(super) async fn arm(page: &Page, id: &PreviewInputMessageId) -> Result<Vec<World>> {
    let worlds = page.snapshots().worlds();
    for world in &worlds {
        world
            .evaluate(page, format!("previewMenu('arm',{})", json!(id)), || Ok(()))
            .await?;
    }
    Ok(worlds)
}

pub(super) async fn read(
    page: &Page,
    id: &PreviewPageId,
    device: &DeviceInput,
    trigger: Trigger,
    worlds: Vec<World>,
) -> Result<()> {
    let mut selected = None;
    for world in &worlds {
        let reading = world
            .evaluate(
                page,
                format!("previewMenu('read',{})", json!(device.message_id)),
                || Ok(()),
            )
            .await?;
        if reading.is_null() {
            continue;
        }
        if !reading.is_object() || selected.is_some() {
            return Ok(());
        }
        selected = Some((world, reading));
    }
    if let Some((world, reading)) = selected {
        let point = if let Some(sent) = trigger.point {
            sent
        } else {
            world
                .point(
                    page,
                    &worlds,
                    device,
                    reading["x"].as_f64().ok_or(EditRefused)?,
                    reading["y"].as_f64().ok_or(EditRefused)?,
                )
                .await?
        };
        let selection_text = reading["selection"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let is_editable = reading["editable"] == true;
        let link_url = reading["link"]
            .as_str()
            .and_then(|link| public_address(Url::parse(link).ok()?).ok());
        offer(
            page.input_owner(),
            device,
            Some(world.clone()),
            PreviewScreencastElement::Menu {
                page_id: id.clone(),
                message_id: device.message_id.clone(),
                point,
                link_url,
                is_editable,
                can_cut: is_editable && selection_text.is_some(),
                can_copy: selection_text.is_some(),
                selection_text,
            },
        );
    }
    Ok(())
}
