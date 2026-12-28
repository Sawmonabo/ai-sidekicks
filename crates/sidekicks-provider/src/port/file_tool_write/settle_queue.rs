//! How a driver hands its file-tool calls to the chat versions' intake: each open on the session's
//! task, ahead of the frames after it, and each settle through the driver's queue. An open
//! reserves its name and a settlement slot. Even if claims fill the text budget, every
//! admitted call can still settle without waiting on a disk write.

use std::collections::HashSet;
use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{mpsc, oneshot, watch};

use crate::port::edit_checkpoint::{ConfirmedEdit, EditReceipt};
use crate::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWritePort,
    FileToolWriteSettled,
};

/// A driver's queue of file-tool settles. The task records each in order and ends on drop.
pub struct FileToolSettleQueue {
    // The bytes of claimed text the settles handed and not yet recorded hold.
    held_claim_bytes: Arc<AtomicUsize>,
    // Use the driver's message budget independently for retained metadata and claimed text.
    held_call_bytes: Arc<AtomicUsize>,
    admitted: Arc<Mutex<HashSet<(SessionId, String)>>>,
    file_tool_writes: Arc<PortRegistration<Arc<dyn FileToolWritePort>>>,
    claim_bytes_budget: usize,
    settles: mpsc::Sender<Settlement>,
}

/// Keeps the queue's claim bytes charged until the intake releases the text, including
/// when another tool call on the same file still has to settle first.
pub struct ClaimHold {
    _call: CallHold,
    _text: Option<ByteHold>,
}

/// The pending open and its result share admission until both retire. Only the
/// intake's acceptance arms an unread settlement if the reader disappears.
pub struct PendingFileToolWrite(Arc<AcceptedCall>);

/// One result can consume this opening, including when a provider reuses an id.
pub struct FileToolCall {
    opening: Arc<AcceptedCall>,
    confirmation: Option<Confirmation>,
}

impl FileToolCall {
    /// Keep the checkpoint's confirmation with its admitted result. Rejected,
    /// unread and abandoned calls drop the work without running it.
    pub fn confirm_edit(
        &mut self,
        receipt: oneshot::Receiver<EditReceipt>,
        outcome: ConfirmedEdit,
        finished: watch::Sender<()>,
    ) {
        self.confirmation = Some(Confirmation {
            receipt,
            outcome,
            _finished: finished,
        });
    }
}

struct Confirmation {
    receipt: oneshot::Receiver<EditReceipt>,
    outcome: ConfirmedEdit,
    _finished: watch::Sender<()>,
}

struct Settlement {
    settled: FileToolWriteSettled,
    hold: ClaimHold,
    confirmation: Option<Confirmation>,
}

struct AcceptedCall {
    opened: FileToolWriteOpened,
    accepted: AtomicBool,
    hold: Option<CallHold>,
    settles: mpsc::Sender<Settlement>,
}

struct CallHold {
    _bytes: ByteHold,
    address: (SessionId, String),
    admitted: Arc<Mutex<HashSet<(SessionId, String)>>>,
}

struct ByteHold {
    held: Arc<AtomicUsize>,
    bytes: usize,
}

impl FileToolSettleQueue {
    /// Starts the task recording each settle on the intake `file_tool_writes`, holding at most
    /// `claim_bytes_budget` of claimed text, and calling `on_recorded` with each settle's call id
    /// once it is recorded: a settle is dropped while the intake is unregistered, one it could not
    /// record is logged, and the task's early end is logged with its cause.
    pub fn start(
        file_tool_writes: Arc<PortRegistration<Arc<dyn FileToolWritePort>>>,
        claim_bytes_budget: usize,
        on_recorded: impl Fn(&str) + Send + 'static,
    ) -> Self {
        let held_claim_bytes = Arc::new(AtomicUsize::new(0));
        let slots = (claim_bytes_budget / size_of::<FileToolWriteSettled>()).max(1);
        let (settles, mut receiver) = mpsc::channel::<Settlement>(slots);
        let intake = Arc::clone(&file_tool_writes);
        let drain = tokio::spawn(async move {
            while let Some(Settlement {
                settled,
                hold,
                confirmation,
            }) = receiver.recv().await
            {
                if let Some(confirmation) = confirmation
                    && let Ok(receipt) = confirmation.receipt.await
                {
                    receipt(confirmation.outcome).await;
                }
                let call_id = settled.call_id.clone();
                if let Some(port) = intake.port() {
                    let session_id = settled.session_id;
                    if let Err(error) = port.settle_file_tool_write(settled, Some(hold)).await {
                        report_file_tool_write_failure(session_id, &call_id, "settle", &*error);
                    }
                }
                on_recorded(&call_id);
            }
        });
        tokio::spawn(async move {
            if let Err(error) = drain.await {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    "the task recording a session's file-tool writes ended early, so the \
                     session's later writes are left to the workspace's watch"
                );
            }
        });
        Self {
            held_claim_bytes,
            held_call_bytes: Arc::new(AtomicUsize::new(0)),
            admitted: Arc::default(),
            file_tool_writes,
            claim_bytes_budget,
            settles,
        }
    }

    /// Reserve a settlement before the intake opens this call. Duplicate calls and calls
    /// past the metadata budget are left to the workspace watch.
    pub fn admit(
        &self,
        session_id: SessionId,
        id_parts: &[&str],
        path: &Path,
    ) -> Option<(PendingFileToolWrite, FileToolCall)> {
        self.file_tool_writes.port()?;
        // One item can carry many paths and a very long id. Charge the whole call
        // name before assembling it, even if the driver's budget is already full.
        let name_bytes = id_parts
            .iter()
            .fold(0_usize, |n, part| n.saturating_add(part.len()));
        let bytes = size_of::<FileToolWriteSettled>()
            .saturating_add(size_of::<AcceptedCall>())
            .saturating_add(name_bytes.saturating_mul(4))
            .saturating_add(path.as_os_str().len().saturating_mul(3));
        let charge = self.charge(&self.held_call_bytes, bytes)?;
        let address = (session_id, id_parts.concat());
        if !lock(&self.admitted).insert(address.clone()) {
            return None;
        }
        let call = Arc::new(AcceptedCall {
            opened: FileToolWriteOpened {
                session_id,
                call_id: address.1.clone(),
                path: path.to_owned(),
            },
            accepted: AtomicBool::new(false),
            hold: Some(CallHold {
                _bytes: charge,
                address,
                admitted: Arc::clone(&self.admitted),
            }),
            settles: self.settles.clone(),
        });
        Some((
            PendingFileToolWrite(Arc::clone(&call)),
            FileToolCall {
                opening: call,
                confirmation: None,
            },
        ))
    }

    /// Hands one result to the intake without waiting, returning false on a rejected or
    /// cancelled open or a closed queue. An over-budget claim settles unread.
    pub fn hand(
        &self,
        session_id: SessionId,
        call: FileToolCall,
        mut outcome: FileToolWriteOutcome,
    ) -> bool {
        let Ok(mut accepted) = Arc::try_unwrap(call.opening) else {
            return false;
        };
        if !*accepted.accepted.get_mut() || accepted.opened.session_id != session_id {
            return false;
        }
        let claim_bytes = claim_text_bytes(&outcome);
        let text = self.charge(&self.held_claim_bytes, claim_bytes);
        if text.is_none() && claim_bytes > 0 {
            tracing::debug!(
                %session_id,
                call_id = accepted.opened.call_id.as_str(),
                claim_bytes,
                "a file tool's claim passed the byte budget and was left to the disk watch"
            );
            outcome = FileToolWriteOutcome::Unread;
        }
        let confirmation = call
            .confirmation
            .filter(|confirmation| match confirmation.outcome {
                ConfirmedEdit::Staged => matches!(outcome, FileToolWriteOutcome::NotWritten),
                ConfirmedEdit::Written { .. }
                | ConfirmedEdit::Missing
                | ConfirmedEdit::Copied
                | ConfirmedEdit::Removed => {
                    matches!(outcome, FileToolWriteOutcome::Claimed(_))
                }
            });
        accepted.send(outcome, text, confirmation)
    }

    /// The bytes of claimed text the settles handed and not yet recorded hold.
    pub fn held_claim_bytes(&self) -> usize {
        self.held_claim_bytes.load(Ordering::Relaxed)
    }

    fn charge(&self, counter: &Arc<AtomicUsize>, bytes: usize) -> Option<ByteHold> {
        if bytes == 0 {
            return None;
        }
        counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                held.checked_add(bytes)
                    .filter(|&total| total <= self.claim_bytes_budget)
            })
            .ok()?;
        Some(ByteHold {
            held: Arc::clone(counter),
            bytes,
        })
    }
}

impl AcceptedCall {
    fn send(
        &mut self,
        outcome: FileToolWriteOutcome,
        text: Option<ByteHold>,
        confirmation: Option<Confirmation>,
    ) -> bool {
        let Some(call) = self.hold.take() else {
            return false;
        };
        // Every admitted call owns at least one slot's worth of bytes through receipt.
        let settled = FileToolWriteSettled {
            session_id: self.opened.session_id,
            call_id: self.opened.call_id.clone(),
            path: std::mem::take(&mut self.opened.path),
            outcome,
        };
        let hold = ClaimHold {
            _call: call,
            _text: text,
        };
        let Err(error) = self.settles.try_send(Settlement {
            settled,
            hold,
            confirmation,
        }) else {
            return true;
        };
        report_file_tool_write_failure(
            self.opened.session_id,
            &self.opened.call_id,
            "settle",
            &error,
        );
        false
    }
}

impl Drop for AcceptedCall {
    fn drop(&mut self) {
        // A driver or its result reader can disappear after the intake opened the path.
        if *self.accepted.get_mut() {
            self.send(FileToolWriteOutcome::Unread, None, None);
        }
    }
}

impl Drop for CallHold {
    fn drop(&mut self) {
        lock(&self.admitted).remove(&self.address);
    }
}

impl Drop for ByteHold {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Open each reserved call in order. A failed open leaves the workspace watch in charge
/// and keeps the driver's remaining metadata charged until that call retires.
pub async fn open_file_tool_writes(
    file_tool_writes: &PortRegistration<Arc<dyn FileToolWritePort>>,
    pending: Vec<PendingFileToolWrite>,
) {
    let Some(port) = file_tool_writes.port() else {
        return;
    };
    for PendingFileToolWrite(call) in pending {
        let opened = &call.opened;
        if let Err(error) = port.open_file_tool_write(opened.clone()).await {
            report_file_tool_write_failure(opened.session_id, &opened.call_id, "open", &*error);
            continue;
        }
        call.accepted.store(true, Ordering::Release);
    }
}

// Include the move source retained alongside the patch until its base is resolved.
fn claim_text_bytes(outcome: &FileToolWriteOutcome) -> usize {
    match outcome {
        FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(text)) => text.len(),
        FileToolWriteOutcome::Claimed(FileToolWriteClaim::Patch {
            unified_diff,
            base_path,
            ..
        }) => unified_diff
            .len()
            .saturating_add(base_path.as_ref().map_or(0, |path| path.as_os_str().len())),
        FileToolWriteOutcome::NotWritten | FileToolWriteOutcome::Unread => 0,
    }
}

fn report_file_tool_write_failure(
    session_id: SessionId,
    call_id: &str,
    step: &'static str,
    error: &(dyn Error + 'static),
) {
    tracing::warn!(
        %session_id,
        call_id,
        step,
        error,
        "the chat versions could not take a file tool's call"
    );
}
