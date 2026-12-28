//! Convert frame pixels into the current page's input coordinates once. A desktop picture
//! already shows the fitted page, so the page host must not apply the agent's fit again.

use std::sync::{Arc, Weak};

use serde_json::{Value, json};
use sidekicks_contracts::preview::marks::PreviewPoint;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::page_host::{
    PreviewMenuTriggerPhase as Phase, PreviewMenuTriggerSet,
};
use sidekicks_contracts::preview::screencast::{
    PreviewDeviceInput as Input, PreviewInputMessageId, PreviewKeyAction, PreviewMouseAction,
    PreviewMouseButton, PreviewScreencastInputSendResponse, PreviewTouchAction,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use tokio_util::sync::CancellationToken;

use super::frames::Geometry;
use super::{Watching, menu};
use crate::cdp::{Page, Result};
use crate::tools::actions;

/// A release belongs to its own press, even where the platform raises a menu on down.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pair {
    /// A mouse press paired with release of the same button.
    Button(PreviewMouseButton),
    /// A press of the dedicated context menu key.
    ContextMenu,
    /// An F10 release paired with a Shift+F10 press.
    F10,
}

/// Attribution captured at debugger dispatch, retained for a subsequent picker or download.
#[derive(Clone)]
pub(crate) struct DeviceInput {
    /// The device that actually sent this command. A reconnect cannot take its menu.
    pub(crate) viewer: super::Viewer,
    /// The id the calling device gets back.
    pub(crate) message_id: PreviewInputMessageId,
    /// The exact subscription which issued this input.
    pub(crate) watching: Weak<Watching>,
    cancel: CancellationToken,
    pub(super) geometry: Geometry,
    pub(super) trigger: Option<Trigger>,
    /// Present only for a matching button release or key up.
    pub(crate) release: Option<Pair>,
}

#[derive(Clone, Copy)]
pub(super) struct Trigger {
    pub(super) point: Option<PreviewPoint>,
    pub(super) pair: Pair,
}

impl DeviceInput {
    /// An input still waiting on debugger capacity cannot survive the viewer.
    pub(crate) fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(crate::pages::Refusal::NoPage.into());
        }
        self.watching
            .upgrade()
            .ok_or(crate::pages::Refusal::NoPage)?
            .check()
    }

    /// Only a physical menu trigger can own a report.
    pub(crate) fn is_trigger(&self) -> bool {
        self.trigger.is_some()
    }

    /// The release following a press is part of the same gesture, never a new menu.
    pub(crate) fn completes(&self, other: &Self) -> bool {
        self.watching.ptr_eq(&other.watching)
            && self
                .release
                .is_some_and(|release| other.trigger.is_some_and(|trigger| trigger.pair == release))
    }
}

pub(super) async fn send(
    page: &Page,
    watching: Arc<Watching>,
    zoom: f64,
    id: &PreviewPageId,
    input: &Input,
    cancel: CancellationToken,
) -> Result<PreviewScreencastInputSendResponse> {
    let geometry = watching.geometry()?;
    // The headless override scales the device itself, so the reported viewport is already
    // in CSS pixels. The desktop scales page contents with its native zoom factor.
    let zoom = if page.headless.is_some() { 1.0 } else { zoom };
    let (method, params) = command(input, geometry, zoom)?;
    let (trigger, release) = trigger(input);
    let message_id = PreviewInputMessageId::new(mint_uuid_v7().to_string()).expect("input UUID");
    let device = DeviceInput {
        viewer: watching.viewer.clone(),
        watching: Arc::downgrade(&watching),
        message_id: message_id.clone(),
        geometry,
        cancel,
        trigger,
        release,
    };
    let worlds = if page.headless.is_some() && trigger.is_some() {
        menu::arm(page, &message_id).await?
    } else {
        Vec::new()
    };
    page.connection
        .device(&page.session, method, params, &device)
        .await?;
    if let Some(trigger) = trigger
        && !worlds.is_empty()
        && let Err(error) = menu::read(page, id, &device, trigger, worlds).await
    {
        tracing::debug!(
            error = error.as_ref(),
            "The page changed while reading its menu"
        );
    }
    Ok(PreviewScreencastInputSendResponse { message_id })
}

fn trigger(input: &Input) -> (Option<Trigger>, Option<Pair>) {
    let set = PreviewMenuTriggerSet::of(sidekicks_platforms::native_platform());
    let (pair, point, pressed, phase) = match input {
        Input::Mouse {
            action,
            button,
            x,
            y,
            modifiers,
            ..
        } if *action != PreviewMouseAction::Move => {
            let phase = if *button == PreviewMouseButton::Right {
                set.right_button
            } else if *button == PreviewMouseButton::Left
                && set.has_control_left_press
                && modifiers.get() & 2 != 0
            {
                Phase::Press
            } else {
                return (
                    None,
                    (*action == PreviewMouseAction::Release).then_some(Pair::Button(*button)),
                );
            };
            (
                Pair::Button(*button),
                Some(PreviewPoint { x: *x, y: *y }),
                *action == PreviewMouseAction::Press,
                phase,
            )
        }
        Input::Key {
            action,
            key,
            modifiers,
            ..
        } => {
            let press = *action == PreviewKeyAction::Down;
            match key.as_str() {
                "ContextMenu" if modifiers.get() == 0 => {
                    (Pair::ContextMenu, None, press, set.context_menu_key)
                }
                "F10" if set.has_shift_f10_press && (modifiers.get() == 8 || !press) => {
                    (Pair::F10, None, press, Phase::Press)
                }
                _ => return (None, None),
            }
        }
        Input::Mouse { .. } | Input::Wheel { .. } | Input::Touch { .. } => return (None, None),
    };
    if pressed == (phase == Phase::Press) {
        (Some(Trigger { point, pair }), None)
    } else {
        (None, (!pressed).then_some(pair))
    }
}

fn command(input: &Input, geometry: Geometry, zoom: f64) -> Result<(&'static str, Value)> {
    let at = |x, y| {
        let (x, y) = geometry.page(PreviewPoint { x, y }, zoom);
        json!({"x":x,"y":y})
    };
    Ok(match input {
        Input::Mouse {
            action,
            x,
            y,
            button,
            click_count,
            modifiers,
        } => {
            let kind = match action {
                PreviewMouseAction::Press => "mousePressed",
                PreviewMouseAction::Move => "mouseMoved",
                PreviewMouseAction::Release => "mouseReleased",
            };
            let button = match button {
                PreviewMouseButton::Left => "left",
                PreviewMouseButton::Right => "right",
                PreviewMouseButton::Middle => "middle",
                PreviewMouseButton::None => "none",
            };
            (
                "Input.dispatchMouseEvent",
                actions::mouse_event(
                    &at(*x, *y),
                    kind,
                    button,
                    u8::try_from(click_count.get())?,
                    u8::try_from(modifiers.get())?,
                ),
            )
        }
        Input::Wheel {
            x,
            y,
            delta_x,
            delta_y,
            modifiers,
        } => {
            let point = at(*x, *y);
            (
                "Input.dispatchMouseEvent",
                json!({"type":"mouseWheel","x":point["x"],"y":point["y"],
                "deltaX":delta_x,"deltaY":delta_y,"modifiers":modifiers}),
            )
        }
        Input::Touch { action, points } => {
            let kind = match action {
                PreviewTouchAction::Start => "touchStart",
                PreviewTouchAction::Move => "touchMove",
                PreviewTouchAction::End => "touchEnd",
                PreviewTouchAction::Cancel => "touchCancel",
            };
            let points: Vec<_> = points
                .iter()
                .map(|point| {
                    let mut data = at(point.x, point.y);
                    data["id"] = json!(point.id);
                    data
                })
                .collect();
            (
                "Input.dispatchTouchEvent",
                json!({"type":kind,"touchPoints":points}),
            )
        }
        Input::Key {
            action,
            key,
            code,
            text,
            modifiers,
        } => {
            let layout = actions::layout_key(code, key.as_str());
            let key_code = layout
                .and_then(|(_, entry)| entry["keyCode"].as_u64())
                .unwrap_or(0);
            // A debugger key must never paste the browser host's clipboard. Device paste
            // arrives with its own text, either through the menu or the soft keyboard.
            if modifiers.get() & 6 != 0 && matches!(key_code, 67 | 86 | 88 | 45)
                || modifiers.get() & 8 != 0 && matches!(key_code, 45 | 46)
            {
                return Err("Use the device menu for clipboard actions.".into());
            }
            let down = *action == PreviewKeyAction::Down;
            let text = text
                .as_ref()
                .filter(|_| down)
                .map_or("", |text| text.as_str());
            let kind = if !down {
                "keyUp"
            } else if text.is_empty() {
                "rawKeyDown"
            } else {
                "keyDown"
            };
            (
                "Input.dispatchKeyEvent",
                json!({"type":kind,"code":code,"key":key,"text":text,
                "windowsVirtualKeyCode":key_code,"modifiers":modifiers}),
            )
        }
    })
}
