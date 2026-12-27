//! The page lock admits one tool at a time. A download started during its inputs
//! keeps its own reply channel, even after the lock passes to a later action.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::preview::screencast::PreviewInputMessageId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use crate::screencast::{DeviceInput, Menu, Watching};

/// The receipt for one admitted transfer. Dropping it also ends a canceled transfer.
pub(crate) type Receipt = oneshot::Sender<PathBuf>;

/// The original browser call, until its last read or an early return.
pub(crate) struct Action<'a>(&'a Owner);

#[derive(Default)]
struct Inputs {
    sent: HashSet<PreviewInputMessageId>,
    started: Vec<oneshot::Receiver<PathBuf>>,
}

#[derive(Default)]
struct Last {
    device: Option<DeviceInput>,
    trigger: Option<DeviceInput>,
    agent: bool,
    menu: Option<Menu>,
}

/// Kept by one live target. Child frames share this same page owner.
#[derive(Default)]
pub(crate) struct Owner {
    /// Paused or writing items reported by the native debugger's host.
    pub(crate) desktop: crate::saves::Desktop,
    /// Chooser awaiting a reply, and files belonging to this document.
    pub(crate) files: crate::choosers::Files,
    /// Shared with the page's child frames and dedicated workers.
    pub(crate) pickers: crate::choosers::picker::Pickers,
    // Main's report can cross a later input from another device in flight.
    relayed: Mutex<VecDeque<DeviceInput>>,
    active: Mutex<Option<Inputs>>,
    last: Mutex<Last>,
}

impl Owner {
    /// Begin collecting input ids only after the caller and document have been checked.
    pub(crate) fn begin(&self) -> Action<'_> {
        *lock(&self.active) = Some(Inputs::default());
        Action(self)
    }

    /// An input reached the actual debugger dispatch boundary.
    pub(crate) fn sent(&self, id: PreviewInputMessageId, device: Option<&DeviceInput>) {
        let mut last = lock(&self.last);
        if !device.is_some_and(|next| {
            last.device
                .as_ref()
                .is_some_and(|prior| next.completes(prior))
        }) {
            last.menu = None;
            last.trigger = device.filter(|input| input.is_trigger()).cloned();
        }
        if let Some(device) = device {
            let mut recent = lock(&self.relayed);
            if recent.len() == 64 {
                recent.pop_front();
            }
            recent.push_back(device.clone());
        }
        last.device = device.cloned();
        last.agent = device.is_none();
        if let Some(inputs) = lock(&self.active).as_mut() {
            inputs.sent.insert(id);
        }
    }

    /// A later local press supersedes the relayed inputs, never already started transfers.
    pub(crate) fn local(&self) {
        *lock(&self.last) = Last::default();
        if let Some(active) = lock(&self.active).as_mut() {
            active.sent.clear();
        }
    }

    /// True only during an admitted tool or workflow call under the page lock.
    pub(crate) fn acting(&self) -> bool {
        lock(&self.active).is_some()
    }

    /// Whether the most recent dispatch belonged to an agent or a workflow tool.
    pub(crate) fn agent(&self) -> bool {
        lock(&self.last).agent
    }

    /// Keep the original input after a disconnect. A delayed download belongs to its device.
    pub(crate) fn device(&self, message: Option<&PreviewInputMessageId>) -> Option<DeviceInput> {
        if let Some(id) = message {
            return lock(&self.relayed)
                .iter()
                .rev()
                .find(|input| &input.message_id == id)
                .cloned();
        }
        lock(&self.last).device.clone()
    }

    /// A paired release can arrive ahead of main's report on a different IPC lane.
    pub(crate) fn trigger(&self, message: &PreviewInputMessageId) -> Option<DeviceInput> {
        lock(&self.last)
            .trigger
            .as_ref()
            .filter(|trigger| &trigger.message_id == message)
            .cloned()
    }

    /// Install only an uncontested menu still belonging to its original input.
    pub(crate) fn offer_menu(&self, menu: Menu) -> bool {
        let mut last = lock(&self.last);
        if last
            .trigger
            .as_ref()
            .is_none_or(|device| device.message_id != menu.message_id)
        {
            return false;
        }
        last.trigger = None;
        last.menu = Some(menu);
        true
    }

    /// One edit can consume the menu. An unrelated viewer cannot dismiss it.
    pub(crate) fn take_menu(
        &self,
        watching: &Arc<Watching>,
        id: &PreviewInputMessageId,
    ) -> Option<Menu> {
        lock(&self.last)
            .menu
            .take_if(|menu| menu.belongs_to(watching, id))
    }

    /// Navigation retires an editable selection, never the last input's pending download.
    pub(crate) fn dismiss(&self) {
        let mut last = lock(&self.last);
        last.trigger = None;
        last.menu = None;
    }

    /// The pipe receives the page's own events in order. Main additionally identifies
    /// the last relayed input, which may predate this call.
    pub(crate) fn started(&self, message: Option<&PreviewInputMessageId>) -> Option<Receipt> {
        if !self.agent() {
            return None;
        }
        let mut active = lock(&self.active);
        let inputs = active.as_mut()?;
        if inputs.sent.is_empty() || inputs.started.len() == 64 {
            return None;
        }
        if message.is_some_and(|id| !inputs.sent.contains(id)) {
            return None;
        }
        let (send, receive) = oneshot::channel();
        inputs.started.push(receive);
        Some(send)
    }
}

impl Action<'_> {
    /// Stop accepting new starts before releasing the page lock. The outer tool
    /// deadline bounds the remaining transfers without holding up another caller.
    pub(crate) fn pending(self) -> Vec<oneshot::Receiver<PathBuf>> {
        lock(&self.0.active)
            .take()
            .map(|inputs| inputs.started)
            .unwrap_or_default()
    }
}

impl Drop for Action<'_> {
    fn drop(&mut self) {
        lock(&self.0.active).take();
    }
}
