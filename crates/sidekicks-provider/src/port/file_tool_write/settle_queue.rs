//! How a driver hands its file-tool calls to the chat versions' intake: each open on the session's
//! task, ahead of the frames after it, and each settle through one queue per session whose task
//! records them in the order handed, so no frame waits on a version's disk read or writes. The
//! settles queued hold at most a budget of claimed text, or one larger claim alone; a claim that
//! would pass it is handed on unread, so the intake reads that file from the disk instead.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::mpsc;

use crate::port::file_tool_write::{
    FileToolWriteClaim, FileToolWriteOpened, FileToolWriteOutcome, FileToolWritePort,
    FileToolWriteSettled,
};

/// One session's queue of file-tool settles, recorded on the intake by a task of its own in the
/// order handed; the task ends once this is dropped with the session.
pub struct FileToolSettleQueue {
    // The bytes of claimed text the settles handed and not yet recorded hold.
    held_claim_bytes: Arc<AtomicUsize>,
    // The most claimed text the queued settles hold, but for one larger claim alone.
    claim_bytes_budget: usize,
    settles: mpsc::UnboundedSender<FileToolWriteSettled>,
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
        let (settles, mut receiver) = mpsc::unbounded_channel::<FileToolWriteSettled>();
        let recorded_bytes = Arc::clone(&held_claim_bytes);
        let drain = tokio::spawn(async move {
            while let Some(settled) = receiver.recv().await {
                let call_id = settled.call_id.clone();
                let claim_bytes = claim_text_bytes(&settled.outcome);
                if let Some(port) = file_tool_writes.port() {
                    let session_id = settled.session_id;
                    if let Err(error) = port.settle_file_tool_write(settled).await {
                        report_file_tool_write_failure(session_id, &call_id, "settle", &*error);
                    }
                }
                recorded_bytes.fetch_sub(claim_bytes, Ordering::Relaxed);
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
            claim_bytes_budget,
            settles,
        }
    }

    /// Hands `settled` to the queue's task, never waiting. A claim that would take the held text
    /// past the budget goes unread, holding no text, so the intake reads the disk. `false`, logged,
    /// when the ended task could not take it, its bytes given back.
    pub fn hand(&self, mut settled: FileToolWriteSettled) -> bool {
        let claim_bytes = claim_text_bytes(&settled.outcome);
        if claim_bytes > 0 && !self.hold_claim_bytes(claim_bytes) {
            tracing::debug!(
                session_id = %settled.session_id,
                call_id = settled.call_id.as_str(),
                claim_bytes,
                "a file tool's claimed text would pass the settle queue's budget, so the intake \
                 reads its file from the disk"
            );
            settled.outcome = FileToolWriteOutcome::Unread;
        }
        let Err(error) = self.settles.send(settled) else {
            return true;
        };
        let settled = &error.0;
        self.held_claim_bytes
            .fetch_sub(claim_text_bytes(&settled.outcome), Ordering::Relaxed);
        report_file_tool_write_failure(settled.session_id, &settled.call_id, "settle", &error);
        false
    }

    /// The bytes of claimed text the settles handed and not yet recorded hold.
    pub fn held_claim_bytes(&self) -> usize {
        self.held_claim_bytes.load(Ordering::Relaxed)
    }

    // Counts `claim_bytes` more as held, when they fit the budget or nothing is held yet.
    fn hold_claim_bytes(&self, claim_bytes: usize) -> bool {
        self.held_claim_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |held| {
                held.checked_add(claim_bytes)
                    .filter(|&total| held == 0 || total <= self.claim_bytes_budget)
            })
            .is_ok()
    }
}

/// Hands each of `opened` to the intake `file_tool_writes`, in order; dropped while it is
/// unregistered, and a call it could not hold logged.
pub async fn open_file_tool_writes(
    file_tool_writes: &PortRegistration<Arc<dyn FileToolWritePort>>,
    opened: Vec<FileToolWriteOpened>,
) {
    let Some(port) = file_tool_writes.port() else {
        return;
    };
    for opened in opened {
        let (session_id, call_id) = (opened.session_id, opened.call_id.clone());
        if let Err(error) = port.open_file_tool_write(opened).await {
            report_file_tool_write_failure(session_id, &call_id, "open", &*error);
        }
    }
}

// The bytes of file text `outcome` holds.
fn claim_text_bytes(outcome: &FileToolWriteOutcome) -> usize {
    match outcome {
        FileToolWriteOutcome::Claimed(FileToolWriteClaim::Text(text)) => text.len(),
        FileToolWriteOutcome::Claimed(FileToolWriteClaim::Patch { unified_diff, .. }) => {
            unified_diff.len()
        }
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
