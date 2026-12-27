//! One outstanding delivery per proven peer. The subscription pulls one part under
//! stream credit. A browser must also request the exact offset before each part.

use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::screencast::{
    PreviewScreencastElement as Element, PreviewScreencastSaveAcknowledgeRequest as Ack,
    PreviewScreencastSaveReadRequest as Read,
};
use sidekicks_contracts::preview::staging::PreviewSaveId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_std::mutex_lock::lock;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Area, Staging, held};
use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Refusal;
use crate::screencast::{DeviceInput, Viewer, Watching};

/// Durable delivery order and live stream ownership for both hosts.
pub(crate) struct Queue {
    changes: watch::Sender<()>,
    saves: Mutex<VecDeque<Save>>,
    // Serializes disk commits on the blocking pool. Devices reading their
    // own file and the debugger reader never wait for a snapshot to finish.
    pub(super) last: Mutex<u64>,
    active: Mutex<HashMap<Scope, CancellationToken>>,
}

#[derive(PartialEq, Eq, Hash)]
enum Scope {
    Session(SessionId),
    SignIn(PreviewPageId),
}

pub(super) struct Save {
    pub(super) path: PathBuf,
    pub(super) receipt: held::Receipt,
    pub(super) handle: Option<PathBuf>,
    pub(super) original: Weak<Watching>,
    pub(super) transfer: Option<Transfer>,
}

pub(super) struct Transfer {
    viewer: Weak<Watching>,
    id: PreviewSaveId,
    offset: u64,
    requested: bool,
    retiring: bool,
}

fn live(viewer: &Weak<Watching>) -> bool {
    viewer
        .upgrade()
        .is_some_and(|watching| !watching.ended.is_cancelled())
}

impl Queue {
    pub(super) fn open(root: &Path) -> Result<Self> {
        let saves = held::restore(root)?;
        let last = Mutex::new(saves.back().map_or(0, |entry| entry.receipt.order));
        Ok(Self {
            changes: watch::channel(()).0,
            saves: Mutex::new(saves),
            last,
            active: Mutex::default(),
        })
    }

    /// Wake the current device feeds after a queue change.
    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// Drop only this exact subscription’s credit and offset.
    pub(crate) fn detached(&self, watching: &Arc<Watching>) {
        let viewer = Arc::downgrade(watching);
        for save in lock(&self.saves).iter_mut() {
            if save
                .transfer
                .as_ref()
                .is_some_and(|t| !t.retiring && t.viewer.ptr_eq(&viewer))
            {
                save.transfer = None;
                save.original = Weak::new();
            }
        }
        self.changes.send_replace(());
    }

    fn publish(&self, area: &Area, device: &DeviceInput, source: held::Source) -> Result<()> {
        let mut order = lock(&self.last);
        *order = order.checked_add(1).ok_or(Refusal::FilePath)?;
        let save = held::stage(area, device, source, *order)?;
        let previous = {
            let mut saves = lock(&self.saves);
            let old = save.handle.as_ref().and_then(|path| {
                let index = saves.iter().position(|item| {
                    item.handle.as_ref() == Some(path) && item.transfer.is_none()
                })?;
                saves.remove(index)
            });
            saves.push_back(save);
            old
        };
        self.changes.send_replace(());
        if let Some(old) = previous {
            held::remove(area.staging.root(), &old.path)?;
        }
        Ok(())
    }

    fn identify<'a>(
        saves: &'a mut VecDeque<Save>,
        watching: &Arc<Watching>,
        id: &PreviewSaveId,
    ) -> Result<&'a mut Save> {
        watching.check()?;
        let viewer = Arc::downgrade(watching);
        saves
            .iter_mut()
            .find(|s| {
                s.transfer
                    .as_ref()
                    .is_some_and(|t| !t.retiring && t.viewer.ptr_eq(&viewer) && &t.id == id)
            })
            .ok_or_else(|| Refusal::NoPage.into())
    }

    fn request(&self, watching: &Arc<Watching>, request: &Read) -> Result<()> {
        let mut saves = lock(&self.saves);
        let save = Self::identify(&mut saves, watching, &request.save_id)?;
        let transfer = save.transfer.as_mut().ok_or(Refusal::NoPage)?;
        if !matches!(watching.viewer.peer, PeerId::Device { .. })
            || transfer.offset != request.offset.get()
            || transfer.offset >= save.receipt.size.get()
        {
            return Err(Refusal::FilePath.into());
        }
        transfer.requested = true;
        watching.wake();
        Ok(())
    }

    fn acknowledge(&self, root: &Path, watching: &Arc<Watching>, id: &PreviewSaveId) -> Result<()> {
        let _order = lock(&self.last);
        let path = {
            let mut saves = lock(&self.saves);
            let save = Self::identify(&mut saves, watching, id)?;
            save.transfer.as_mut().ok_or(Refusal::NoPage)?.retiring = true;
            save.path.clone()
        };
        if let Err(error) = held::remove(root, &path) {
            if let Some(transfer) = lock(&self.saves)
                .iter_mut()
                .find(|s| s.path == path)
                .and_then(|s| s.transfer.as_mut())
            {
                transfer.retiring = false;
            }
            self.changes.send_replace(());
            return Err(error.into());
        }
        lock(&self.saves).retain(|save| save.path != path);
        self.changes.send_replace(());
        Ok(())
    }

    fn select<'a>(
        saves: &'a mut VecDeque<Save>,
        watching: &Arc<Watching>,
        session: Option<SessionId>,
        page: &PreviewPageId,
    ) -> Option<&'a mut Save> {
        let viewer = Arc::downgrade(watching);
        let ours = |save: &Save| {
            save.receipt.peer == watching.viewer.peer
                && save.receipt.channel_key == watching.viewer.channel_key
        };
        let mut selected = None;
        let mut earlier_live = false;
        for (index, save) in saves.iter_mut().enumerate().filter(|(_, s)| ours(s)) {
            if let Some(transfer) = &save.transfer {
                if transfer.retiring {
                    return None;
                }
                if live(&transfer.viewer) {
                    if !transfer.viewer.ptr_eq(&viewer) {
                        return None;
                    }
                    selected = Some(index);
                    break;
                }
                save.original = Weak::new();
                save.transfer = None;
            }
            // Other pages can wake first. Do not overtake an earlier delivery
            // on a live page, or mistake that wait for an in-progress transfer.
            if selected.is_none() && !earlier_live {
                if !save.original.ptr_eq(&viewer) && live(&save.original) {
                    earlier_live = true;
                } else if save.receipt.session == session
                    && (session.is_some() || &save.receipt.page == page)
                {
                    selected = Some(index);
                }
            }
        }
        selected.and_then(|index| saves.get_mut(index))
    }

    /// Read one part only when the recipient can consume it.
    pub(crate) async fn next(
        &self,
        root: &Path,
        watching: &Arc<Watching>,
        session: Option<SessionId>,
        page: &PreviewPageId,
    ) -> Result<Option<Element>> {
        let (path, size, id, offset) = {
            let mut saves = lock(&self.saves);
            let Some(save) = Self::select(&mut saves, watching, session, page) else {
                return Ok(None);
            };
            let record = &save.receipt;
            let size = record.size.get();
            let Some(transfer) = &save.transfer else {
                let id = PreviewSaveId::new(mint_uuid_v7().to_string()).expect("save UUID");
                // Only an unoffered write can be replaced by a newer snapshot.
                save.handle = None;
                save.transfer = Some(Transfer {
                    viewer: Arc::downgrade(watching),
                    id: id.clone(),
                    offset: 0,
                    requested: false,
                    retiring: false,
                });
                return Ok(Some(Element::Save {
                    page_id: page.clone(),
                    save_id: id,
                    message_id: record.message_id.clone(),
                    file_name: record.name.clone(),
                    folder_path: record.folder.clone(),
                    size: record.size,
                    is_held: !live(&save.original),
                }));
            };
            if transfer.offset >= size
                || !transfer.requested && matches!(watching.viewer.peer, PeerId::Device { .. })
            {
                return Ok(None);
            }
            (
                save.path.clone(),
                size,
                transfer.id.clone(),
                transfer.offset,
            )
        };
        let root = root.to_owned();
        let read =
            tokio::task::spawn_blocking(move || held::part(&root, &path, size, offset)).await?;
        let mut saves = lock(&self.saves);
        let Ok(current) = Self::identify(&mut saves, watching, &id) else {
            return Ok(None);
        };
        let part = read?;
        let transfer = current.transfer.as_mut().ok_or(Refusal::NoPage)?;
        transfer.offset += u64::try_from(part.as_bytes().len())?;
        transfer.requested = false;
        Ok(Some(Element::SavePart {
            page_id: page.clone(),
            save_id: id,
            part,
            is_last_part: transfer.offset == size,
        }))
    }
}

impl Staging {
    /// Use a shared lease across reopens of the same session.
    pub(crate) fn area(&self, session: Option<SessionId>, page: &PreviewPageId) -> Area {
        let scope = session.map_or_else(|| Scope::SignIn(page.clone()), Scope::Session);
        let ended = lock(&self.queue().active).entry(scope).or_default().clone();
        Area {
            staging: self.clone(),
            session,
            page: page.clone(),
            ended,
        }
    }

    async fn end(&self, scope: Scope) -> Result<()> {
        let staging = self.clone();
        tokio::task::spawn_blocking(move || {
            let queue = staging.queue();
            let _order = lock(&queue.last);
            if let Some(token) = lock(&queue.active).remove(&scope) {
                token.cancel();
            }
            let paths = lock(&queue.saves)
                .iter()
                .filter(|entry| match &scope {
                    Scope::Session(id) => entry.receipt.session == Some(*id),
                    Scope::SignIn(page) => {
                        entry.receipt.session.is_none() && entry.receipt.page == *page
                    }
                })
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>();
            for path in paths {
                held::remove(staging.root(), &path)?;
                lock(&queue.saves).retain(|s| s.path != path);
            }
            queue.changes.send_replace(());
            let name = match scope {
                Scope::Session(id) => id.text().as_str().to_owned(),
                Scope::SignIn(page) => page.as_str().to_owned(),
            };
            match held::remove(staging.folder(), &staging.folder().join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            }
        })
        .await?
    }

    /// A sign-in has no durable owner once its page closes.
    pub(crate) async fn end_sign_in(&self, page: &PreviewPageId) -> Result<()> {
        self.end(Scope::SignIn(page.clone())).await
    }
}

impl Area {
    pub(super) async fn publish(&self, device: &DeviceInput, source: held::Source) -> Result<()> {
        let device = device.clone();
        let area = self.clone();
        tokio::task::spawn_blocking(move || area.staging.queue().publish(&area, &device, source))
            .await?
    }

    /// Publish a snapshot of a completed picker write.
    pub(crate) async fn save_picker(
        &self,
        device: &DeviceInput,
        path: &Path,
        relative: Option<&Path>,
    ) -> Result<()> {
        let result = self
            .publish(
                device,
                held::Source::Picker {
                    path: path.to_owned(),
                    relative: relative.map(Path::to_owned),
                },
            )
            .await;
        if let Err(error) = &result
            && error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::StorageFull)
        {
            self.low_disk(
                device,
                path.file_name()
                    .and_then(|part| part.to_str())
                    .unwrap_or("download"),
            );
        }
        result
    }
}

impl<L: PageLink + 'static> Browser<L> {
    /// Stop using the purged session before its on-disk storage disappears.
    /// Existing page commands finish under the same lock before we remove their files.
    pub async fn purge_session(&self, id: SessionId) -> Result<()> {
        if let Some(session) = self.inner.pages.retire(id) {
            let mut live = session.live.lock().await;
            while let Some((page_id, view)) = live.iter().next() {
                let request = sidekicks_contracts::preview::page::PreviewPageRequest {
                    session_id: id,
                    page_id: page_id.clone(),
                };
                self.dispose(&request, view, None).await?;
                live.remove(&request.page_id);
            }
        }
        self.staging().end(Scope::Session(id)).await
    }

    /// Browser pull credit applies to exactly the offered save on the original subscription.
    pub async fn read_save(&self, viewer: &Viewer, request: Read) -> Result<()> {
        self.with_viewer(
            viewer,
            &request.page_id,
            request.session_id,
            async |_, watching, _| self.staging().queue().request(&watching, &request),
        )
        .await
    }

    /// Cancel and successful completion both release only that viewer's immutable snapshot.
    pub async fn acknowledge_save(&self, viewer: &Viewer, request: Ack) -> Result<()> {
        let watching = self
            .with_viewer(
                viewer,
                &request.page_id,
                request.session_id,
                async |_, watching, _| Ok(watching),
            )
            .await?;
        let staging = self.staging().clone();
        tokio::task::spawn_blocking(move || {
            staging
                .queue()
                .acknowledge(staging.root(), &watching, &request.save_id)
        })
        .await?
    }
}
