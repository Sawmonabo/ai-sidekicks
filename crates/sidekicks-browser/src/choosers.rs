//! One open chooser belongs to the exact page, input and stream which raised it.
//! A reply leaves the reader free while the picker waits on the person or copies files.

mod answer;
pub(crate) mod picker;
mod uploads;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};
use sidekicks_artifact::ingest::service::temporary::TemporaryUploads;
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::screencast::{
    PreviewFileChooserMode as Mode, PreviewScreencastElement as Element,
};
use sidekicks_contracts::preview::staging::PreviewFileName;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio_util::sync::CancellationToken;

use crate::cdp::{Connection, Result};
use crate::input_owner::Owner;
use crate::pages::Refusal;
use crate::saves::{Area, Scratch, Staging, clean_name};
use crate::screencast::DeviceInput;

pub use answer::Answer;

/// Page-owned picker requests and temporary input files.
#[derive(Default)]
pub(crate) struct Files {
    area: OnceLock<Area>,
    pending: Mutex<Option<Arc<Question>>>,
    documents: Mutex<HashMap<String, Arc<Document>>>,
    closed: CancellationToken,
}

struct Document {
    ended: CancellationToken,
    files: Mutex<Vec<Scratch>>,
}

struct Question {
    area: Area,
    device: DeviceInput,
    mode: Mode,
    reply: Mutex<Option<oneshot::Sender<Option<Selection>>>>,
    uploads: AsyncMutex<Option<uploads::Uploads>>,
    canceled: CancellationToken,
}

struct Waiting<'a>(&'a Files, Arc<Question>);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.1.canceled.cancel();
        if let Some(watching) = self.1.device.watching.upgrade() {
            watching.withdraw_chooser(&self.1.device.message_id);
        }
        lock(&self.0.pending).take_if(|item| Arc::ptr_eq(item, &self.1));
    }
}

struct Selection {
    paths: Vec<PathBuf>,
    copies: Vec<Scratch>,
    done: oneshot::Sender<()>,
}

impl Selection {
    // Real handles may outlive the document which opened the picker.
    fn delivered(self) {
        for copy in self.copies {
            copy.keep();
        }
        let _unheard = self.done.send(());
    }
}

impl Files {
    fn document(&self, frame: &str) -> Arc<Document> {
        Arc::clone(
            lock(&self.documents)
                .entry(frame.to_owned())
                .or_insert_with(|| {
                    Arc::new(Document {
                        ended: self.closed.child_token(),
                        files: Mutex::default(),
                    })
                }),
        )
    }

    /// Keep guest copies only after the debugger accepts them, until this frame navigates.
    /// Reject delivery if the frame closed during dispatch.
    pub(crate) fn retain_on_accept(
        &self,
        frame: Option<&str>,
        copies: Vec<Scratch>,
    ) -> Result<impl FnOnce() -> Result<()> + Send + use<>> {
        let document = if copies.is_empty() {
            None
        } else {
            Some(self.document(frame.ok_or(Refusal::NoPage)?))
        };
        Ok(move || {
            if let Some(document) = document {
                if document.ended.is_cancelled() {
                    return Err(Refusal::NoPage.into());
                }
                lock(&document.files).extend(copies);
            }
            Ok(())
        })
    }

    /// Bind this host page to its original staging scope.
    pub(crate) fn attach(
        &self,
        staging: &Staging,
        session: Option<SessionId>,
        page: &PreviewPageId,
    ) {
        self.area.get_or_init(|| staging.area(session, page));
    }

    /// Abandon questions and file inputs on target loss.
    pub(crate) fn closed(&self) {
        self.closed.cancel();
        lock(&self.documents).clear();
    }

    /// The staging lease for downloads and picker writes.
    pub(crate) fn area(&self) -> Result<&Area> {
        self.area.get().ok_or_else(|| Refusal::NoPage.into())
    }

    async fn choose(
        &self,
        device: &DeviceInput,
        mode: Mode,
        accept: Option<NonEmptyText>,
    ) -> Result<Option<Selection>> {
        device.check()?;
        let watching = device.watching.upgrade().ok_or(Refusal::NoPage)?;
        let (reply, answer) = oneshot::channel();
        let area = self.area()?;
        let question = Arc::new(Question {
            area: area.clone(),
            device: device.clone(),
            mode,
            reply: Mutex::new(Some(reply)),
            uploads: AsyncMutex::default(),
            canceled: self.closed.child_token(),
        });
        {
            let mut pending = lock(&self.pending);
            if pending.is_some() {
                return Err(Refusal::NoPage.into());
            }
            *pending = Some(Arc::clone(&question));
        }
        let _waiting = Waiting(self, Arc::clone(&question));
        watching.file_event(Element::FileChooser {
            page_id: area.page.clone(),
            message_id: device.message_id.clone(),
            mode,
            accept,
        })?;
        tokio::select! {
            ()=watching.ended.cancelled()=>Ok(None),
            ()=question.canceled.cancelled()=>Ok(None),
            ()=tokio::time::sleep(TemporaryUploads::LIFETIME),if area.session.is_none()=>Ok(None),
            result=answer=>Ok(result?),
        }
    }

    async fn new_file(&self, device: &DeviceInput, name: &str) -> Result<PathBuf> {
        let result = self.area()?.new_staged_file(name, 0).await;
        if let Err(error) = &result
            && error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::StorageFull)
        {
            self.canceled(device, name);
        }
        let (scratch, path, _) = result?;
        scratch.keep();
        Ok(path)
    }

    async fn saved(
        &self,
        device: &DeviceInput,
        path: &Path,
        relative: Option<&Path>,
    ) -> Result<()> {
        self.area()?.save_picker(device, path, relative).await
    }

    fn canceled(&self, device: &DeviceInput, name: &str) {
        if let Ok(area) = self.area() {
            area.low_disk(device, name);
        }
    }
}

impl Area {
    /// Create a private file for one picker, preserving the staging reserve.
    pub(crate) async fn new_staged_file(
        &self,
        name: &str,
        size: u64,
    ) -> Result<(Scratch, PathBuf, std::fs::File)> {
        let area = self.clone();
        let leaf = clean_name(name);
        tokio::task::spawn_blocking(move || {
            let scratch = area.scratch()?;
            let path = scratch.path.join(leaf);
            scratch.room(size)?;
            let file = std::fs::File::create_new(&path)?;
            Ok((scratch, path, file))
        })
        .await?
    }

    /// Report only to the viewer that initiated the write.
    pub(crate) fn low_disk(&self, device: &DeviceInput, name: &str) {
        if let Some(watching) = device.watching.upgrade()
            && let Some(file_name) = PreviewFileName::new(clean_name(name))
            && let Err(error) = watching.file_event(Element::SaveCanceled {
                page_id: self.page.clone(),
                file_name,
                on_this_computer: None,
            })
        {
            tracing::debug!(
                error = error.as_ref(),
                "The Preview device left before the disk notice"
            );
        }
    }
}

/// Called on the debugger reader. Consume only device inputs, leaving agent modals untouched.
pub(crate) fn observe(
    connection: &Arc<Connection>,
    session: &str,
    method: &str,
    params: &Value,
    owner: &Arc<Owner>,
) -> Result<bool> {
    picker::observe(connection, session, method, params, owner)?;
    match method {
        "Page.frameNavigated" | "Page.frameDetached" => {
            let frame = params["frame"]["id"]
                .as_str()
                .or_else(|| params["frameId"].as_str());
            if let Some(frame) = frame
                && let Some(document) = lock(&owner.files.documents).remove(frame)
            {
                document.ended.cancel();
            }
        }
        "Page.fileChooserOpened" => {
            let Some(device) = owner.device(None) else {
                return Ok(!owner.agent());
            };
            let Some(node) = params["backendNodeId"].as_u64() else {
                return Ok(true);
            };
            let document = owner.files.document(crate::cdp::field(params, "frameId")?);
            let mode = if params["mode"] == "selectMultiple" {
                Mode::SelectMultiple
            } else {
                Mode::SelectSingle
            };
            let session = session.to_owned();
            let connection = Arc::clone(connection);
            let owner = Arc::clone(owner);
            tokio::spawn(async move {
                if let Err(error) = file_input(
                    &connection,
                    &session,
                    &owner,
                    &device,
                    &document,
                    node,
                    mode,
                )
                .await
                {
                    tracing::debug!(
                        error = error.as_ref(),
                        "Couldn't set the Preview input's files"
                    );
                }
            });
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}

async fn file_input(
    connection: &Connection,
    session: &str,
    owner: &Owner,
    device: &DeviceInput,
    document: &Document,
    node: u64,
    mode: Mode,
) -> Result<()> {
    let input = connection
        .call(
            Some(session),
            "DOM.describeNode",
            json!({"backendNodeId":node}),
        )
        .await?;
    let accept = input["node"]["attributes"]
        .as_array()
        .and_then(|attrs| {
            attrs
                .as_chunks::<2>()
                .0
                .iter()
                .find(|pair| pair[0] == "accept")
        })
        .and_then(|pair| pair[1].as_str())
        .and_then(|s| NonEmptyText::new(s.to_owned()));
    let choice = tokio::select! {
        biased;
        () = document.ended.cancelled() => return Ok(()),
        choice = owner.files.choose(device, mode, accept) => choice?,
    };
    let Some(selection) = choice else {
        return Ok(());
    };
    connection
        .device_checked(
            session,
            "DOM.setFileInputFiles",
            json!({"backendNodeId":node,"files":selection.paths}),
            device,
            || {
                if document.ended.is_cancelled() {
                    return Err(Refusal::NoPage.into());
                }
                Ok(())
            },
        )
        .await?;
    lock(&document.files).extend(selection.copies);
    let _unheard = selection.done.send(());
    Ok(())
}

/// Validate both incoming choices and restored save paths before cleaning any component.
pub(crate) fn relative(path: &str) -> bool {
    !path.contains(['\\', '\0'])
        && !path
            .as_bytes()
            .get(1)
            .is_some_and(|c| *c == b':' && path.as_bytes()[0].is_ascii_alphabetic())
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}
