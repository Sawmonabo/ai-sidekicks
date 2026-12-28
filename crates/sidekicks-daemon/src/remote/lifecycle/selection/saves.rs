//! A selected desktop consumes save parts on the machine stream. Main receives
//! the announcement only once the original stream has staged the complete file.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::sync::{Arc, Mutex, Weak};

use sidekicks_browser::saves::Staging;
use sidekicks_client::transport::json_rpc::RawReply;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::preview::methods::PreviewScreencastSaveAcknowledge;
use sidekicks_contracts::preview::page_host::PreviewSaveRead;
use sidekicks_contracts::preview::screencast::{
    PreviewScreencastElement as Element, PreviewScreencastSaveAcknowledgeRequest as Target,
    PreviewScreencastSubscribeRequest,
};
use sidekicks_contracts::preview::staging::{
    PREVIEW_FILE_PART_MAX_BYTES, PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES, PreviewFilePart,
    PreviewSaveId, PreviewSaveReadResponse,
};
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::attachment::parse_received;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    DispatchError, EncodedValue, Reply, Request, encode_checked, read_params,
};
use sidekicks_platforms::volume_free_bytes;
use sidekicks_std::mutex_lock::lock;
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use super::{State, View, proxy};

pub(super) type Files = Mutex<HashMap<PreviewSaveId, Arc<Ready>>>;

pub(super) struct Ready {
    generation: u64,
    target: Target,
    file: Mutex<File>,
    size: u64,
}

// Only the live stream and its pending acknowledgment can retire this exact
// save. An old acknowledgment cannot affect a later stream's copy.
pub(super) struct Receipt {
    view: Weak<View>,
    id: PreviewSaveId,
    file: Weak<Ready>,
}

pub(super) struct Capture {
    view: Weak<View>,
    generation: u64,
    page: PreviewScreencastSubscribeRequest,
    pending: Option<Pending>,
    published: Option<Receipt>,
}

struct Pending {
    notice: Element,
    size: u64,
    remaining: u64,
    // Low space means discard the remaining bytes, under the same lane
    // credit, before acknowledging the discarded save to its owner.
    file: Option<File>,
}

fn unavailable() -> DomainError {
    DomainError::new(
        "This page save is unavailable",
        RefusalCode::PreviewFilePathRefused,
    )
}

fn refused() -> DispatchError {
    DispatchError::Refused(unavailable())
}

fn fault(error: impl std::error::Error + Send + Sync + 'static) -> DispatchError {
    DispatchError::Internal(Box::new(error))
}

fn current(view: &View, generation: u64) -> bool {
    if view.ended().is_some() {
        return false;
    }
    let state = view.client.status.borrow();
    state.generation == generation && matches!(state.state, State::Connected(_))
}

pub(super) async fn read(
    view: Arc<View>,
    generation: u64,
    request: Request,
    cancel: CancellationToken,
) -> Result<Reply, DispatchError> {
    let params = read_params::<PreviewSaveRead>(request.params.as_deref(), request.attachments)?;
    let item = lock(&view.saves)
        .get(&params.save_id)
        .filter(|item| item.generation == generation)
        .cloned()
        .ok_or_else(refused)?;
    let offset = params.offset.get();
    let remaining = item.size.checked_sub(offset).ok_or_else(refused)?;
    let length =
        usize::try_from(remaining.min(PREVIEW_FILE_PART_MAX_BYTES as u64)).map_err(fault)?;
    let stored = Arc::clone(&item);
    let response = spawn_blocking(move || {
        let mut file = lock(&stored.file);
        file.seek(SeekFrom::Start(offset)).map_err(fault)?;
        let mut bytes = vec![0; length];
        file.read_exact(&mut bytes).map_err(fault)?;
        encode_checked(&PreviewSaveReadResponse {
            part: PreviewFilePart::new(bytes.into()).expect("the read fits one part"),
            is_last_part: remaining == length as u64,
        })
    })
    .await
    .map_err(fault)??;
    if cancel.is_cancelled() {
        return Err(DispatchError::Canceled);
    }
    if !current(&view, generation)
        || !lock(&view.saves)
            .get(&params.save_id)
            .is_some_and(|file| Arc::ptr_eq(file, &item))
    {
        return Err(refused());
    }
    Ok(Reply::Result(response))
}

pub(super) fn acknowledge(
    view: &Arc<View>,
    generation: u64,
    request: &Request,
) -> Result<Receipt, DispatchError> {
    let target = read_params::<PreviewScreencastSaveAcknowledge>(
        request.params.as_deref(),
        request.attachments.clone(),
    )?;
    let saves = lock(&view.saves);
    let file = saves
        .get(&target.save_id)
        .filter(|item| item.generation == generation && item.target == target)
        .ok_or_else(refused)?;
    Ok(Receipt {
        view: Arc::downgrade(view),
        id: target.save_id,
        file: Arc::downgrade(file),
    })
}

impl Receipt {
    pub(super) fn remove(self) {
        if let Some(view) = self.view.upgrade() {
            let mut saves = lock(&view.saves);
            if saves
                .get(&self.id)
                .is_some_and(|file| Weak::ptr_eq(&Arc::downgrade(file), &self.file))
            {
                saves.remove(&self.id);
            }
        }
    }
}

impl Capture {
    pub(super) fn new(
        view: &Arc<View>,
        generation: u64,
        page: PreviewScreencastSubscribeRequest,
    ) -> Self {
        Self {
            view: Arc::downgrade(view),
            generation,
            page,
            pending: None,
            published: None,
        }
    }

    pub(super) async fn consume(
        &mut self,
        reply: RawReply,
    ) -> Result<Option<EncodedValue>, DispatchError> {
        let view = self.view.upgrade().ok_or_else(refused)?;
        let next =
            parse_received::<Element>(reply.json.get().as_bytes(), reply.attachments.clone())
                // Only the top-level message is guaranteed to omit the received value.
                .map_err(|error| {
                    DispatchError::Refused(unavailable().with_source(error.to_string()))
                })?;
        match next {
            Element::Save {
                ref page_id, size, ..
            } => {
                if *page_id != self.page.page_id || self.pending.is_some() {
                    return Err(refused());
                }
                if let Some(previous) = self.published.take() {
                    previous.remove();
                }
                let size = size.get();
                let staging = view.staging.clone();
                let file = spawn_blocking(move || {
                    if has_space(&staging, size)? {
                        match staging.temporary_file() {
                            Ok(file) => Ok(Some(file)),
                            Err(error) if error.kind() == io::ErrorKind::StorageFull => Ok(None),
                            Err(error) => Err(error),
                        }
                    } else {
                        Ok(None)
                    }
                })
                .await
                .map_err(fault)?
                .map_err(fault)?;
                self.pending = Some(Pending {
                    notice: next,
                    size,
                    remaining: size,
                    file,
                });
            }
            Element::SavePart {
                page_id,
                save_id,
                part,
                is_last_part,
            } => {
                let pending = self.pending.as_mut().ok_or_else(refused)?;
                if page_id != self.page.page_id
                    || !matches!(&pending.notice, Element::Save { save_id: id, .. } if *id == save_id)
                {
                    return Err(refused());
                }
                let remaining = pending.remaining;
                pending.remaining = remaining
                    .checked_sub(part.as_bytes().len() as u64)
                    .ok_or_else(refused)?;
                if is_last_part != (pending.remaining == 0) {
                    return Err(refused());
                }
                if let Some(mut file) = pending.file.take() {
                    let staging = view.staging.clone();
                    pending.file = spawn_blocking(move || {
                        if !has_space(&staging, remaining)? {
                            return Ok(None);
                        }
                        match file.write_all(part.as_bytes()) {
                            Ok(()) => Ok(Some(file)),
                            Err(error) if error.kind() == io::ErrorKind::StorageFull => Ok(None),
                            Err(error) => Err(error),
                        }
                    })
                    .await
                    .map_err(fault)?
                    .map_err(fault)?;
                }
            }
            Element::SaveCanceled {
                page_id, file_name, ..
            } => {
                if page_id != self.page.page_id {
                    return Err(refused());
                }
                return encode_checked(&Element::SaveCanceled {
                    page_id,
                    file_name,
                    on_this_computer: None,
                })
                .map(Some);
            }
            Element::Frame { .. } | Element::Menu { .. } | Element::FileChooser { .. } => {
                return Ok(Some(proxy::encode(reply)));
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|save| save.remaining == 0)
        {
            let done = self
                .pending
                .take()
                .expect("the save reached its declared size");
            return self.finish(&view, done).await.map(Some);
        }
        Ok(None)
    }

    async fn finish(&mut self, view: &View, done: Pending) -> Result<EncodedValue, DispatchError> {
        let Element::Save {
            ref save_id,
            ref file_name,
            ..
        } = done.notice
        else {
            return Err(refused());
        };
        if !current(view, self.generation) {
            return Err(refused());
        }
        let target = Target {
            page_id: self.page.page_id.clone(),
            session_id: self.page.session_id,
            save_id: save_id.clone(),
        };
        let Some(file) = done.file else {
            let ack = {
                let status = view.client.status.borrow();
                if status.generation != self.generation
                    || !matches!(status.state, State::Connected(_))
                {
                    return Err(refused());
                }
                view.client
                    .rpc
                    .call_current::<PreviewScreencastSaveAcknowledge>(&target, &view.stop)
            };
            ack.await.map_err(|error| proxy::failure(&error))?;
            return encode_checked(&Element::SaveCanceled {
                page_id: target.page_id,
                file_name: file_name.clone(),
                on_this_computer: Some(True::default()),
            });
        };
        let ready = Arc::new(Ready {
            generation: self.generation,
            target,
            file: Mutex::new(file),
            size: done.size,
        });
        let mut entries = lock(&view.saves);
        if entries.contains_key(save_id) {
            return Err(refused());
        }
        self.published = Some(Receipt {
            view: self.view.clone(),
            id: save_id.clone(),
            file: Arc::downgrade(&ready),
        });
        entries.insert(save_id.clone(), ready);
        encode_checked(&done.notice)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(previous) = self.published.take() {
            previous.remove();
        }
    }
}

fn has_space(staging: &Staging, remaining: u64) -> io::Result<bool> {
    Ok(
        volume_free_bytes(staging.folder())?.saturating_sub(remaining)
            >= PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES,
    )
}
