//! Executor replies complete only their own requests. A replacement handle
//! accumulates the digest of its contiguous blocks without retaining their bytes.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::STANDARD;
use base64::read::DecoderReader;
use serde_json::value::RawValue;
use sha2::{Digest as _, Sha256};
use sidekicks_provider::port::edit_checkpoint::{
    ConfirmedEdit, EditCheckpointRequest, EditReceipt,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::task::TaskTracker;

use super::FileConnection;
use crate::exec_relay::executor::CodexExecutor;
use crate::exec_relay::message::{ClientParams, RoutedMessage, text_of};
use crate::exec_relay::methods::FS_CLOSE_METHOD;
use crate::transport::socket::CODEX_MAX_RECEIVED_MESSAGE_BYTES;

/// Dropped from the relay's request table at answer, cancellation or disconnect.
pub(in crate::exec_relay) type FileAnswer = Box<dyn FnOnce(Option<&RawValue>, bool) + Send>;

/// Metadata charged until the last receipt ends, independently of the pre-copy slots.
pub(in crate::exec_relay) struct Confirmations {
    budget: Arc<Semaphore>,
    handles: Mutex<HashMap<String, Handle>>,
}

type Handle = Arc<Mutex<Option<Replacement>>>;

struct Replacement {
    receipt: Pending,
    digest: Sha256,
    next: u64,
    opened: bool,
    blocks: usize,
    closed: Option<oneshot::Sender<()>>,
}

/// A version and its share of the connection's metadata allowance.
pub(super) struct Pending {
    receipt: EditReceipt,
    path: PathBuf,
    _hold: OwnedSemaphorePermit,
}

impl Default for Confirmations {
    fn default() -> Self {
        Self {
            budget: Arc::new(Semaphore::new(CODEX_MAX_RECEIVED_MESSAGE_BYTES)),
            handles: Mutex::default(),
        }
    }
}

impl Confirmations {
    pub(super) fn keep(
        &self,
        request: &EditCheckpointRequest,
        path: &Path,
        receipt: EditReceipt,
    ) -> Option<Pending> {
        let bytes = size_of_val(&*receipt)
            .saturating_add(size_of::<Replacement>())
            .saturating_add(path.as_os_str().len().saturating_mul(2))
            .saturating_add(
                request
                    .tool_call_id
                    .as_ref()
                    .map_or(0, |id| id.as_str().len()),
            );
        let charge = u32::try_from(bytes).ok()?;
        let hold = Arc::clone(&self.budget)
            .try_acquire_many_owned(charge)
            .ok()?;
        Some(Pending {
            receipt,
            path: path.to_owned(),
            _hold: hold,
        })
    }

    pub(super) fn path(&self, handle: &str) -> Option<PathBuf> {
        let state = lock(&self.handles).get(handle).cloned()?;
        lock(&state)
            .as_ref()
            .map(|write| write.receipt.path.clone())
    }

    pub(super) fn has_handles(&self) -> bool {
        !lock(&self.handles).is_empty()
    }
}

impl FileConnection {
    /// Read the relayed line. Its request and handle ids are unique even
    /// when clients choose identical names or reuse a name after a close.
    pub(super) fn observe(
        &self,
        executor: &CodexExecutor,
        line: &str,
        mut kept: Vec<Pending>,
        tasks: &TaskTracker,
        finished: oneshot::Sender<()>,
    ) {
        let Some(message) = RoutedMessage::<ClientParams<'_>>::read(line) else {
            return;
        };
        let (Some(id), Some(method), Some(params)) =
            (message.id, message.method.as_deref(), message.params)
        else {
            return;
        };
        let closed = self.closed.clone();
        let tasks = tasks.clone();
        let complete =
            move |edits: Vec<Pending>, outcome: ConfirmedEdit, finished: oneshot::Sender<()>| {
                if !closed.is_cancelled() && !edits.is_empty() {
                    tasks.spawn(async move {
                        let _completion = finished;
                        for edit in edits {
                            (edit.receipt)(outcome).await;
                        }
                    });
                }
            };
        match method {
            "fs/writeFile" | "fs/remove" | "fs/copy" if !kept.is_empty() => {
                let outcome = match method {
                    "fs/writeFile" => {
                        let mut digest = Sha256::new();
                        if append(&mut digest, params.data_base64).is_none() {
                            return;
                        }
                        ConfirmedEdit::Written {
                            digest: digest.finalize().into(),
                            original: None,
                        }
                    }
                    "fs/remove" => ConfirmedEdit::Removed,
                    _ => ConfirmedEdit::Copied,
                };
                executor.observe_file(
                    id,
                    None,
                    Box::new(move |result, missing| {
                        if result.is_some() {
                            complete(kept, outcome, finished);
                        } else if missing && matches!(outcome, ConfirmedEdit::Written { .. }) {
                            complete(kept, ConfirmedEdit::Missing, finished);
                        }
                    }),
                );
            }
            "fs/open" if !kept.is_empty() => {
                let Some(handle) = params.handle_id.and_then(text_of) else {
                    return;
                };
                let mut handles = lock(&self.confirmations.handles);
                if handles.contains_key(&handle) {
                    return;
                }
                let state = Arc::new(Mutex::new(Some(Replacement {
                    receipt: kept.pop().expect("a replace has one receipt"),
                    digest: Sha256::new(),
                    next: 0,
                    opened: false,
                    blocks: 0,
                    closed: None,
                })));
                handles.insert(handle.clone(), Arc::clone(&state));
                drop(handles);
                let expected = handle.clone();
                let owner = Arc::downgrade(&self.confirmations);
                executor.observe_file(
                    id,
                    Some(&handle),
                    Box::new(move |result, missing| {
                        let actual = result
                            .and_then(|value| {
                                serde_json::from_str::<ClientParams<'_>>(value.get()).ok()
                            })
                            .and_then(|params| params.handle_id)
                            .and_then(text_of);
                        if actual.as_deref() == Some(expected.as_str()) {
                            if let Some(write) = lock(&state).as_mut() {
                                write.opened = true;
                            }
                        } else if let Some(owner) = owner.upgrade() {
                            if missing && let Some(write) = lock(&state).take() {
                                complete(vec![write.receipt], ConfirmedEdit::Missing, finished);
                            }
                            let mut handles = lock(&owner.handles);
                            if handles
                                .get(&expected)
                                .is_some_and(|live| Arc::ptr_eq(live, &state))
                            {
                                handles.remove(&expected);
                            }
                        }
                    }),
                );
            }
            "fs/writeBlock" | FS_CLOSE_METHOD => {
                let Some(handle) = params.handle_id.and_then(text_of) else {
                    return;
                };
                let closing = method == FS_CLOSE_METHOD;
                let state = if closing {
                    lock(&self.confirmations.handles).remove(&handle)
                } else {
                    lock(&self.confirmations.handles).get(&handle).cloned()
                };
                let Some(state) = state else { return };
                {
                    let mut pending = lock(&state);
                    let Some(write) = pending.as_mut() else {
                        return;
                    };
                    // Closing a pending open can cancel it. Only acknowledged
                    // handles can attest to bytes.
                    if !write.opened || (!closing && !write.block(&params)) {
                        *pending = None;
                        return;
                    }
                }
                executor.observe_file(
                    id,
                    None,
                    Box::new(move |result, _| {
                        let mut pending = lock(&state);
                        if result.is_none() {
                            *pending = None;
                            return;
                        }
                        let Some(write) = pending.as_mut() else {
                            return;
                        };
                        if closing {
                            write.closed = Some(finished);
                        } else {
                            write.blocks -= 1;
                        }
                        if write.blocks == 0
                            && let Some(done) = write.closed.take()
                            && let Some(write) = pending.take()
                        {
                            complete(
                                vec![write.receipt],
                                ConfirmedEdit::Written {
                                    digest: write.digest.finalize().into(),
                                    original: None,
                                },
                                done,
                            );
                        }
                    }),
                );
            }
            _ => {}
        }
    }
}

impl Replacement {
    fn block(&mut self, params: &ClientParams<'_>) -> bool {
        let offset = params
            .offset
            .and_then(|value| serde_json::from_str::<u64>(value.get()).ok());
        if offset != Some(self.next) {
            return false;
        }
        let Some(count) = append(&mut self.digest, params.chunk).filter(|count| *count > 0) else {
            return false;
        };
        let Some(next) = self.next.checked_add(count) else {
            return false;
        };
        self.next = next;
        self.blocks += 1;
        true
    }
}

fn append(digest: &mut Sha256, field: Option<&RawValue>) -> Option<u64> {
    let encoded = field.and_then(text_of)?;
    let mut decoder = DecoderReader::new(encoded.as_bytes(), &STANDARD);
    let mut buffer = [0; 8192];
    let mut length = 0;
    loop {
        let read = decoder.read(&mut buffer).ok()?;
        if read == 0 {
            return Some(length);
        }
        digest.update(&buffer[..read]);
        length += read as u64;
    }
}
